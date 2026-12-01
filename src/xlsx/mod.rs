//! Excel（SpreadsheetML，ECMA-376 第 1 部分第 18 章）转 Markdown：每个工作表一个二级标题和一张表。
//!
//! 单元格输出显示值：数值按单元格样式的数字格式渲染（[`numfmt`]），共享字符串、行内字符串、
//! 布尔、错误值照原样。表的范围是有内容的单元格的外接矩形，第一行当表头；合并区域只有左上角有值。
//! 公式只取缓存的结果，不重新计算。图表、图片、批注不输出。

mod datefmt;
mod numfmt;
mod pivot;
mod sheet;

use std::collections::HashMap;

use crate::md::{Block, cell_into, escape, render};
use crate::opc::{self, Rels};
use crate::xml::{Reader, Tok, local_name};
use crate::zip::Zip;
use crate::{Converted, Error, Options, check_deadline};

/// 预归一化共享字符串连续存储：每个 `<si>` 在加载工作簿时只做一次 `cell_into` 与空判，
/// 表格中数千次重复引用直接按偏移零扫描直拷。
pub(crate) struct SharedStrings {
    /// 已按 `md::cell_into` 归一化后的连续文本缓冲。
    text: String,
    /// `(start, end, raw_len, non_empty)`。
    entries: Vec<(u32, u32, u32, bool)>,
}

impl SharedStrings {
    #[inline]
    pub(crate) fn get(&self, idx: usize) -> Option<(&str, usize, bool)> {
        let &(a, b, raw_len, non_empty) = self.entries.get(idx)?;
        Some((
            &self.text[a as usize..b as usize],
            raw_len as usize,
            non_empty,
        ))
    }

    #[inline]
    pub(crate) fn cell_str(&self, idx: u32) -> &str {
        match self.entries.get(idx as usize) {
            Some(&(a, b, _, _)) => &self.text[a as usize..b as usize],
            None => "",
        }
    }
}

enum StyleFmt {
    General,
    Compiled(numfmt::Compiled),
}

pub(crate) struct Book {
    shared: SharedStrings,
    /// cellXfs 下标 → O(1) 预编译格式（零 `RefCell`/`HashMap` 查找）。
    styles: Vec<StyleFmt>,
    /// styles.xml 里的自定义格式：格式 id → 格式代码（供透视表覆盖格式查表）。
    custom: HashMap<u32, String>,
    date1904: bool,
    /// 透视表覆盖格式缓存（仅透视表区域使用）。
    pivot_compiled: std::cell::RefCell<HashMap<u32, std::rc::Rc<numfmt::Compiled>>>,
}

impl Book {
    /// 一个数值单元格的显示值，追加到 `out` 末尾。
    /// 返回 `true` 表示追加的字符串保证不含空白、换行、`|` 或非 ASCII 字符，可直接走 `push_raw_cell`。
    #[inline]
    fn number_into(&self, raw: &str, style: usize, pivot: Option<u32>, out: &mut String) -> bool {
        let own = self.styles.get(style).unwrap_or(&StyleFmt::General);
        match (own, pivot) {
            (StyleFmt::General, None) => {
                // Matula (1968) 定理零解析直通路径
                if numfmt::general_str_into(raw, out) {
                    return true;
                }
                let Ok(v) = raw.trim().parse::<f64>() else {
                    out.push_str(raw);
                    return false;
                };
                numfmt::general_into(v, out);
                true
            }
            (StyleFmt::Compiled(compiled), _) => {
                let Ok(v) = raw.trim().parse::<f64>() else {
                    out.push_str(raw);
                    return false;
                };
                out.push_str(&numfmt::format_compiled(v, compiled, self.date1904));
                false
            }
            (StyleFmt::General, Some(id)) => {
                let code = code_of(&self.custom, id);
                if code.eq_ignore_ascii_case("general") {
                    if numfmt::general_str_into(raw, out) {
                        return true;
                    }
                    let Ok(v) = raw.trim().parse::<f64>() else {
                        out.push_str(raw);
                        return false;
                    };
                    numfmt::general_into(v, out);
                    return true;
                }
                let Ok(v) = raw.trim().parse::<f64>() else {
                    out.push_str(raw);
                    return false;
                };
                let cached = self.pivot_compiled.borrow().get(&id).cloned();
                let compiled = cached.unwrap_or_else(|| {
                    let c = std::rc::Rc::new(numfmt::compile(&code));
                    self.pivot_compiled.borrow_mut().insert(id, c.clone());
                    c
                });
                out.push_str(&numfmt::format_compiled(v, &compiled, self.date1904));
                false
            }
        }
    }
}

fn code_of(custom: &HashMap<u32, String>, id: u32) -> String {
    custom
        .get(&id)
        .cloned()
        .or_else(|| numfmt::builtin(id).map(str::to_string))
        .unwrap_or_else(|| "General".into())
}

pub(crate) fn convert(zip: &Zip<'_>, opts: &Options<'_>) -> Result<Converted, Error> {
    let main = opc::main_part(zip, "xl/workbook.xml")?;
    let xml = zip
        .read_text_cow(&main)?
        .ok_or_else(|| Error::Malformed("no xl/workbook.xml".into()))?;
    let rels = Rels::of(zip, &main)?;
    let (sheets, date1904) = workbook(&xml)?;
    let shared = match rels.first("sharedStrings") {
        Some(r) => zip
            .read_text_cow(&r.target)?
            .map(|x| shared_strings(&x))
            .transpose()?
            .unwrap_or(SharedStrings {
                text: String::new(),
                entries: Vec::new(),
            }),
        None => SharedStrings {
            text: String::new(),
            entries: Vec::new(),
        },
    };
    let (styles, custom) = match rels.first("styles") {
        Some(r) => zip
            .read_text_cow(&r.target)?
            .map(|x| cell_formats(&x))
            .transpose()?
            .unwrap_or_default(),
        None => Default::default(),
    };
    let book = Book {
        shared,
        styles,
        custom,
        date1904,
        pivot_compiled: Default::default(),
    };

    let mut out = Converted::default();
    let mut blocks = Vec::new();
    let mut budget = opts.limits.max_cells;
    for (name, rid) in &sheets {
        check_deadline(opts)?;
        blocks.push(Block::Heading(2, escape(name)));
        let Some(rel) = rels.get(rid).filter(|r| r.kind == "worksheet") else {
            continue;
        };
        let Some(sx) = zip.read_text_cow(&rel.target)? else {
            continue;
        };
        let pivots = pivot::areas(zip, &rel.target)?;
        let grid = sheet::read(&sx, &book, &pivots, opts, &mut budget, &mut out.warnings)?;
        if grid.rows() > 0 {
            blocks.push(Block::Grid(grid));
        }
        if crate::budget::exhausted() {
            break;
        }
    }
    out.parts = sheets.len();
    out.markdown = render(&blocks);
    opc::core_properties(zip, &mut out)?;
    Ok(out)
}

/// 工作表（名字、关系 id，按工作簿里的顺序）和日期系统。
pub(crate) fn workbook(xml: &str) -> Result<(Vec<(String, String)>, bool), Error> {
    let mut sheets = Vec::new();
    let mut date1904 = false;
    let mut r = Reader::new(xml);
    while let Some(t) = r.next()? {
        let Tok::Start(name, a) = t else { continue };
        match local_name(name) {
            "workbookPr" => date1904 = a.get("date1904").is_some_and(|v| v == "1" || v == "true"),
            "sheet" => {
                if let (Some(n), Some(id)) = (a.get("name"), a.get("id")) {
                    sheets.push((n.into_owned(), id.into_owned()));
                }
            }
            _ => {}
        }
    }
    Ok((sheets, date1904))
}

/// sharedStrings.xml：每个 `si` 的文字（富文本各段拼起来，注音 `rPh` 不要），一次性预归一化进连续缓冲。
fn shared_strings(xml: &str) -> Result<SharedStrings, Error> {
    let mut text = String::with_capacity(xml.len() / 3);
    let mut entries = Vec::new();
    let mut raw_buf = String::new();
    let mut r = Reader::new(xml);
    while let Some(t) = r.next()? {
        let Tok::Start(name, _) = t else { continue };
        if local_name(name) != "si" {
            continue;
        }
        raw_buf.clear();
        let mut depth = 1;
        while let Some(t) = r.next()? {
            match t {
                Tok::Start(n, _) => match local_name(n) {
                    "t" => r.text_until_end_into(&mut raw_buf)?,
                    "rPh" | "phoneticPr" => r.skip()?,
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
        let raw_len = u32::try_from(raw_buf.len()).unwrap_or(u32::MAX);
        let non_empty = !raw_buf.trim().is_empty();
        let start = u32::try_from(text.len()).map_err(|_| Error::TooLarge("shared strings"))?;
        if non_empty {
            cell_into(&mut text, &raw_buf);
        }
        let end = u32::try_from(text.len()).map_err(|_| Error::TooLarge("shared strings"))?;
        entries.push((start, end, raw_len, non_empty));
    }
    Ok(SharedStrings { text, entries })
}

/// styles.xml：每个单元格格式（cellXfs/xf）直接预编译为 `StyleFmt`，以及自定义格式表。
fn cell_formats(xml: &str) -> Result<(Vec<StyleFmt>, HashMap<u32, String>), Error> {
    let mut custom: HashMap<u32, String> = HashMap::new();
    let mut ids = Vec::new();
    let mut in_xfs = false;
    let mut r = Reader::new(xml);
    while let Some(t) = r.next()? {
        match t {
            Tok::Start(name, a) => match local_name(name) {
                "numFmt" => {
                    if let (Some(id), Some(code)) = (
                        a.get("numFmtId").and_then(|v| v.parse().ok()),
                        a.get("formatCode"),
                    ) {
                        custom.insert(id, code.into_owned());
                    }
                }
                "cellXfs" => in_xfs = true,
                "xf" if in_xfs => {
                    ids.push(
                        a.get("numFmtId")
                            .and_then(|v| v.parse::<u32>().ok())
                            .unwrap_or(0),
                    );
                    r.skip()?;
                }
                _ => {}
            },
            Tok::End(name) if local_name(name) == "cellXfs" => in_xfs = false,
            _ => {}
        }
    }
    let styles = ids
        .into_iter()
        .map(|id| {
            let code = code_of(&custom, id);
            if code.eq_ignore_ascii_case("general") {
                StyleFmt::General
            } else {
                StyleFmt::Compiled(numfmt::compile(&code))
            }
        })
        .collect();
    Ok((styles, custom))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zip::tests::build;

    fn xlsx(sheets: &[(&str, &str)], shared: &str, styles: &str) -> Vec<u8> {
        let mut wb = String::from(r#"<workbook xmlns:r="r"><workbookPr/><sheets>"#);
        let mut rels = String::from("<Relationships>");
        let mut parts: Vec<(String, String)> = Vec::new();
        for (i, (name, data)) in sheets.iter().enumerate() {
            wb += &format!(r#"<sheet name="{name}" sheetId="{i}" r:id="s{i}"/>"#);
            rels += &format!(
                r#"<Relationship Id="s{i}" Type="x/worksheet" Target="worksheets/sheet{i}.xml"/>"#
            );
            parts.push((
                format!("xl/worksheets/sheet{i}.xml"),
                format!("<worksheet><sheetData>{data}</sheetData></worksheet>"),
            ));
        }
        wb += "</sheets></workbook>";
        rels += r#"<Relationship Id="ss" Type="x/sharedStrings" Target="sharedStrings.xml"/><Relationship Id="st" Type="x/styles" Target="styles.xml"/></Relationships>"#;
        parts.push(("xl/workbook.xml".into(), wb));
        parts.push(("xl/_rels/workbook.xml.rels".into(), rels));
        parts.push((
            "xl/sharedStrings.xml".into(),
            format!("<sst>{shared}</sst>"),
        ));
        parts.push(("xl/styles.xml".into(), styles.into()));
        let refs: Vec<(&str, &[u8], bool)> = parts
            .iter()
            .map(|(n, d)| (n.as_str(), d.as_bytes(), true))
            .collect();
        build(&refs)
    }

    #[test]
    fn sheets_become_headed_tables_with_display_values() {
        let shared = "<si><t>Name</t></si><si><r><t>Da</t></r><r><t>te</t></r><rPh><t>x</t></rPh></si><si><t>Bob | Jr</t></si>";
        let styles = r#"<styleSheet><numFmts><numFmt numFmtId="164" formatCode="0.0%"/></numFmts><cellXfs><xf numFmtId="0"/><xf numFmtId="14"/><xf numFmtId="164"/></cellXfs></styleSheet>"#;
        let s1 = r#"<row r="2"><c r="B2" t="s"><v>0</v></c><c r="C2" t="s"><v>1</v></c><c r="D2"><v>3</v></c></row>
<row r="3"><c r="B3" t="s"><v>2</v></c><c r="C3" s="1"><v>37653</v></c><c r="D3" s="2"><v>0.279</v></c></row>
<row r="4"><c r="B4" t="b"><v>1</v></c><c r="C4" t="e"><v>#N/A</v></c><c r="D4" t="inlineStr"><is><t>inline</t></is></c></row>"#;
        let bytes = xlsx(&[("Data", s1), ("Empty", "")], shared, styles);
        let got = crate::convert(&bytes, crate::Format::Xlsx, &Options::default()).unwrap();
        assert_eq!(
            got.markdown,
            "## Data\n\n| Name | Date | 3 |\n| --- | --- | --- |\n| Bob \\| Jr | 2/1/2003 | 27.9% |\n| TRUE | #N/A | inline |\n\n## Empty\n"
        );
        assert_eq!(got.parts, 2);
    }

    #[test]
    fn hidden_rows_and_columns_are_left_out() {
        let s = r#"<cols><col min="2" max="2" hidden="1"/></cols>
<row r="1"><c r="A1"><v>1</v></c><c r="B1"><v>2</v></c><c r="C1"><v>3</v></c></row>
<row r="2" hidden="1"><c r="A2"><v>4</v></c></row><row r="3"><c r="A3"><v>5</v></c></row>"#;
        let bytes = xlsx(&[("S", s)], "", "<styleSheet/>");
        let got = crate::convert(&bytes, crate::Format::Xlsx, &Options::default()).unwrap();
        assert_eq!(got.markdown, "## S\n\n| 1 | 3 |\n| --- | --- |\n| 5 |  |\n");
    }

    #[test]
    fn huge_and_sparse_sheets_are_capped() {
        let s = r#"<row r="1"><c r="A1"><v>1</v></c></row><row r="1048576"><c r="XFD1048576"><v>2</v></c></row>"#;
        let bytes = xlsx(&[("Wide", s)], "", "<styleSheet/>");
        let got = crate::convert(&bytes, crate::Format::Xlsx, &Options::default()).unwrap();
        assert!(got.markdown.len() < 10_000, "{}", got.markdown.len());
        assert!(!got.warnings.is_empty());
        let rows: String = (1..=50)
            .map(|i| {
                format!(
                    r#"<row r="{i}"><c r="A{i}"><v>{i}</v></c><c r="B{i}"><v>{i}</v></c></row>"#
                )
            })
            .collect();
        let bytes = xlsx(&[("Long", &rows)], "", "<styleSheet/>");
        let opts = Options {
            limits: crate::Limits {
                max_cells: 20,
                ..Default::default()
            },
            ..Default::default()
        };
        let got = crate::convert(&bytes, crate::Format::Xlsx, &opts).unwrap();
        assert_eq!(
            got.markdown.lines().filter(|l| l.starts_with("| ")).count(),
            11
        );
        assert!(
            got.warnings.iter().any(|w| w.contains("cell limit")),
            "{:?}",
            got.warnings
        );
    }

    #[test]
    fn repeated_large_shared_string_stops_at_output_budget_without_cloning() {
        let big_str = "X".repeat(32 << 10);
        let shared = format!("<sst><si><t>{big_str}</t></si></sst>");
        let mut sheet = String::from("<worksheet><sheetData>");
        for r in 1..=2000 {
            sheet.push_str(&format!(
                r#"<row r="{r}"><c r="A{r}" t="s"><v>0</v></c></row>"#
            ));
        }
        sheet.push_str("</sheetData></worksheet>");
        let bytes = build(&[
            ("[Content_Types].xml", b"<Types/>", false),
            (
                "xl/workbook.xml",
                br#"<workbook><sheets><sheet name="S" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
                false,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                br#"<Relationships><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
                false,
            ),
            ("xl/sharedStrings.xml", shared.as_bytes(), false),
            ("xl/worksheets/sheet1.xml", sheet.as_bytes(), false),
        ]);
        let opts = Options {
            limits: crate::Limits {
                max_output_bytes: 256 << 10,
                ..Default::default()
            },
            ..Default::default()
        };
        let (res, peak) =
            crate::test_probe::peak(|| crate::convert(&bytes, crate::Format::Xlsx, &opts));
        let doc = res.unwrap();
        assert!(doc.markdown.len() <= opts.limits.max_output_bytes);
        assert!(
            peak < 4 << 20,
            "shared string amplification peaked at {peak} bytes"
        );
    }

    #[test]
    fn matula_general_fast_path_matches_f64_general_exactly() {
        let cases = [
            "0",
            "-0",
            "+0",
            "0.000",
            "-0.00",
            "000123.4500",
            "1",
            "-1",
            "42",
            "3.1415926535897",
            "0.25",
            "0.50",
            "12345678901234",
            "-12345678901234",
            "99999999999999",
            "0.00000123456789",
            "0.000000001",
            "0.0000000001",
            "1000000000000000",
            "999999999999999",
            "1e5",
            "1.23E-10",
            " 12.50 ",
            "-0.00001",
            "0.10000000000000",
        ];
        for s in cases {
            let mut fast = String::new();
            if numfmt::general_str_into(s, &mut fast) {
                let mut ref_out = String::new();
                let v: f64 = s.trim().parse().unwrap();
                numfmt::general_into(v, &mut ref_out);
                assert_eq!(fast, ref_out, "mismatch on {s:?}");
            }
        }
        // 伪随机 1..14 位有效数字小数全面对拍
        let mut seed = 0x517c_c1b7_2722_0a95u64;
        for _ in 0..20_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let neg = (seed & 1) != 0;
            let n = (seed >> 1) % 99_999_999_999_999; // <= 14 digits
            let scale = ((seed >> 48) % 6) as usize;
            let raw = if scale == 0 {
                format!("{}{n}", if neg { "-" } else { "" })
            } else {
                let div = 10u64.pow(scale as u32);
                format!(
                    "{}{}.{:0scale$}",
                    if neg { "-" } else { "" },
                    n / div,
                    n % div
                )
            };
            let mut fast = String::new();
            if numfmt::general_str_into(&raw, &mut fast) {
                let mut ref_out = String::new();
                numfmt::general_into(raw.parse::<f64>().unwrap(), &mut ref_out);
                assert_eq!(fast, ref_out, "random mismatch on {raw:?}");
            }
        }
    }

    #[test]
    fn hostile_coords_hidden_cols_and_fast_row_attrs_never_panic_or_diverge() {
        // 1. row=u32::MAX 后跟无 r 属性行 + 25 位超大行号引用不溢出
        let s1 = r#"<row r="4294967295"><c r="B4294967295"><v>1</v></c></row><row><c r="A9999999999999999999999999"><v>2</v></c></row>"#;
        let z1 = xlsx(&[("S", s1)], "", "<styleSheet/>");
        let zip1 = Zip::open(&z1, &crate::Limits::default()).unwrap();
        let got1 = convert(&zip1, &Options::default()).unwrap();
        assert!(got1.markdown.contains("| 2 | 1 |"), "{}", got1.markdown);

        // 2. 畸形隐藏列（min > max 与多个巨型范围求和）不下溢也不上溢
        let s2 = r#"<cols><col min="10" max="5" hidden="1"/><col min="0" max="10" hidden="1"/><col min="0" max="4294967294" hidden="1"/></cols><row r="1"><c r="Z1"><v>7</v></c></row>"#;
        let z2 = xlsx(&[("S", s2)], "", "<styleSheet/>");
        let zip2 = Zip::open(&z2, &crate::Limits::default()).unwrap();
        assert!(convert(&zip2, &Options::default()).is_ok());

        // 3. try_fast_xlsx 对重复 hidden 属性（首次生效）及 Unicode 空白属性与慢路径完全一致
        let fast_dup = r#"<row r="1" hidden="0" hidden="1"><c r="A1"><v>42</v></c></row>"#;
        let slow_dup = r#"<row r="1" x:d="0" hidden="0" hidden="1"><c r="A1"><v>42</v></c></row>"#;
        assert_eq!(
            crate::convert(
                &xlsx(&[("S", fast_dup)], "", "<styleSheet/>"),
                crate::Format::Xlsx,
                &Options::default()
            )
            .unwrap()
            .markdown,
            crate::convert(
                &xlsx(&[("S", slow_dup)], "", "<styleSheet/>"),
                crate::Format::Xlsx,
                &Options::default()
            )
            .unwrap()
            .markdown,
        );

        let fast_ws = "<row r=\"1\" \u{a0}hidden=\"1\"><c r=\"A1\"><v>42</v></c></row>";
        let slow_ws = "<row r=\"1\" x:d=\"0\" \u{a0}hidden=\"1\"><c r=\"A1\"><v>42</v></c></row>";
        assert_eq!(
            crate::convert(
                &xlsx(&[("S", fast_ws)], "", "<styleSheet/>"),
                crate::Format::Xlsx,
                &Options::default()
            )
            .unwrap()
            .markdown,
            crate::convert(
                &xlsx(&[("S", slow_ws)], "", "<styleSheet/>"),
                crate::Format::Xlsx,
                &Options::default()
            )
            .unwrap()
            .markdown,
        );

        // 4. max_columns > u32::MAX 不截断为 0
        if usize::BITS >= 64 {
            let mut opts = Options::default();
            opts.limits.max_columns = 1usize << 32;
            let got = crate::convert(
                &xlsx(
                    &[(
                        "S",
                        r#"<row r="1"><c r="A1"><v>1</v></c><c r="B1"><v>2</v></c></row>"#,
                    )],
                    "",
                    "<styleSheet/>",
                ),
                crate::Format::Xlsx,
                &opts,
            )
            .unwrap();
            assert!(got.markdown.contains("| 1 | 2 |"), "{}", got.markdown);
        }
    }
}
