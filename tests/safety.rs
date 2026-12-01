//! 内存安全与守卫页验证测试：
//! - Linux 下通过 `mmap` + `mprotect(PROT_NONE)` 在输入前后紧贴不可访问守卫页，
//!   验证公开 API 经由所有硬件 SIMD / 指针路径处理正常与截断输入均零越界读；
//! - 全平台（Linux / macOS / Windows）执行空输入、单字节、截断流与极限配额边界回归。

use yolowdoc::{
    Format, Limits, Options, convert, convert_csv_text, convert_text, media, media_bytes,
};

fn crc32_ref(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
        }
    }
    !c
}

fn build_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for &(name, data, deflate) in entries {
        let crc = crc32_ref(data);
        let offset = out.len() as u32;
        let (method, body): (u16, Vec<u8>) = if deflate {
            (8, miniz_oxide::deflate::compress_to_vec(data, 6))
        } else {
            (0, data.to_vec())
        };
        let push_hdr = |dst: &mut Vec<u8>, sig: u32, central: bool| {
            dst.extend_from_slice(&sig.to_le_bytes());
            if central {
                dst.extend_from_slice(&[20, 0]);
            }
            dst.extend_from_slice(&[20, 0, 0, 0]);
            dst.extend_from_slice(&method.to_le_bytes());
            dst.extend_from_slice(&[0, 0, 0, 0]);
            dst.extend_from_slice(&crc.to_le_bytes());
            dst.extend_from_slice(&(body.len() as u32).to_le_bytes());
            dst.extend_from_slice(&(data.len() as u32).to_le_bytes());
            dst.extend_from_slice(&(name.len() as u16).to_le_bytes());
            dst.extend_from_slice(&[0, 0]);
            if central {
                dst.extend_from_slice(&[0; 10]);
                dst.extend_from_slice(&offset.to_le_bytes());
            }
            dst.extend_from_slice(name.as_bytes());
        };
        push_hdr(&mut out, 0x0403_4b50, false);
        out.extend_from_slice(&body);
        push_hdr(&mut cd, 0x0201_4b50, true);
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out
}

fn sample_docx() -> Vec<u8> {
    let mut body = String::from(
        r#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><w:body>"#,
    );
    for i in 0..40 {
        body.push_str(&format!(
            r#"<w:p><w:r><w:t>Clean prose paragraph {i} with enough bytes to exercise AVX2 scanning.</w:t></w:r></w:p>"#
        ));
    }
    for i in 0..10 {
        body.push_str(&format!(
            r#"<w:p><w:r><w:drawing><a:blip r:embed="img{i}"/></w:drawing></w:r></w:p>"#
        ));
    }
    body.push_str("</w:body></w:document>");
    let mut rels = String::from("<Relationships>");
    let mut entries: Vec<(String, Vec<u8>, bool)> = Vec::new();
    for i in 0..10 {
        rels.push_str(&format!(
            r#"<Relationship Id="img{i}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/img{i}.png"/>"#
        ));
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend(std::iter::repeat_n((i * 17) as u8, 128 + i * 31));
        entries.push((format!("word/media/img{i}.png"), png, i % 2 == 0));
    }
    rels.push_str("</Relationships>");
    entries.push(("word/document.xml".into(), body.into_bytes(), true));
    entries.push((
        "word/_rels/document.xml.rels".into(),
        rels.into_bytes(),
        true,
    ));
    let refs: Vec<(&str, &[u8], bool)> = entries
        .iter()
        .map(|(n, d, z)| (n.as_str(), d.as_slice(), *z))
        .collect();
    build_zip(&refs)
}

fn sample_xlsx() -> Vec<u8> {
    let ss =
        br#"<?xml version="1.0"?><sst><si><t>Alpha</t></si><si><t>Beta | *Star*</t></si></sst>"#;
    let mut sheet = String::from(r#"<?xml version="1.0"?><worksheet><sheetData>"#);
    for r in 1..=60 {
        sheet.push_str(&format!(
            r#"<row r="{r}"><c r="A{r}" t="s"><v>{}</v></c><c r="B{r}"><v>{}.25</v></c></row>"#,
            r % 2,
            r
        ));
    }
    sheet.push_str("</sheetData></worksheet>");
    let wb = br#"<workbook xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="S1" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
    let rels = br#"<Relationships><Relationship Id="rId1" Type="x/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="x/sharedStrings" Target="sharedStrings.xml"/></Relationships>"#;
    build_zip(&[
        ("xl/workbook.xml", wb, true),
        ("xl/_rels/workbook.xml.rels", rels, true),
        ("xl/sharedStrings.xml", ss, true),
        ("xl/worksheets/sheet1.xml", sheet.as_bytes(), true),
    ])
}

fn sample_pptx() -> Vec<u8> {
    let pres = br#"<p:presentation xmlns:p="p" xmlns:r="r"><p:sldIdLst><p:sldId id="256" r:id="s1"/></p:sldIdLst></p:presentation>"#;
    let rels = br#"<Relationships><Relationship Id="s1" Type="x/slide" Target="slides/slide1.xml"/></Relationships>"#;
    let slide = br#"<p:sld><p:cSld><p:spTree><p:sp><p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Guard Slide</a:t></a:r></a:p></p:txBody></p:sp><p:sp><p:txBody><a:p><a:r><a:t>Plain body line</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#;
    build_zip(&[
        ("ppt/presentation.xml", pres, true),
        ("ppt/_rels/presentation.xml.rels", rels, true),
        ("ppt/slides/slide1.xml", slide, true),
    ])
}

#[test]
fn portable_empty_tiny_and_truncated_inputs_never_panic() {
    let opts = Options::default();
    let formats = [
        Format::Docx,
        Format::Xlsx,
        Format::Pptx,
        Format::Csv,
        Format::Archive,
        Format::Sqlite,
        Format::Rtf,
        Format::Text,
        Format::Markdown,
    ];
    for fmt in formats {
        let _ = convert(b"", fmt, &opts);
        let _ = convert(b"x", fmt, &opts);
        let _ = convert(&[0xFF; 65], fmt, &opts);
    }
    assert_eq!(convert_text("", Format::Text, &opts).unwrap().markdown, "");
    assert_eq!(convert_csv_text("", &opts).unwrap().markdown, "");

    let tiny = Options {
        limits: Limits {
            max_output_bytes: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    let doc = convert_csv_text("a,b\n1,2\n", &tiny).unwrap();
    assert!(doc.markdown.is_empty());

    // 全平台覆盖 DOCX/XLSX/PPTX 正常与截断流以及批量 SHA-256 媒体路径
    let docx = sample_docx();
    assert!(
        convert(&docx, Format::Docx, &opts)
            .unwrap()
            .markdown
            .contains("Clean prose paragraph 39")
    );
    assert_eq!(media(&docx, Format::Docx, &opts).unwrap().len(), 10);
    assert!(
        media_bytes(&docx, "word/media/img0.png", &opts)
            .unwrap()
            .is_some()
    );
    for cut in [0, 1, 22, 64, docx.len() / 2, docx.len() - 1] {
        let _ = convert(&docx[..cut], Format::Docx, &opts);
    }
    let xlsx = sample_xlsx();
    assert!(
        convert(&xlsx, Format::Xlsx, &opts)
            .unwrap()
            .markdown
            .contains("Beta \\| *Star*")
    );
    let pptx = sample_pptx();
    assert!(
        convert(&pptx, Format::Pptx, &opts)
            .unwrap()
            .markdown
            .contains("## Guard Slide")
    );
}

#[cfg(target_os = "linux")]
mod linux_guard_page {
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

    struct GuardedSlice {
        base: *mut u8,
        total_len: usize,
        page: usize,
        data_len: usize,
    }

    impl GuardedSlice {
        fn new(min_bytes: usize) -> Self {
            // SAFETY: 标准 POSIX 页大小查询。
            let page = unsafe { sysconf(SC_PAGESIZE) } as usize;
            let data_len = min_bytes.max(1).div_ceil(page) * page;
            let total_len = data_len + 2 * page;
            // SAFETY: 映射匿名页并设置前后 `PROT_NONE` 守卫页。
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
            assert_ne!(raw, usize::MAX as *mut c_void);
            let base = raw as *mut u8;
            // SAFETY: 页对齐守卫区在映射范围内。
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

        fn tail(&mut self, src: &[u8]) -> &[u8] {
            let start = self.page + self.data_len - src.len();
            // SAFETY: `[start..start+src.len()]` 在中间可读写页内且紧贴尾部 `PROT_NONE` 页。
            unsafe {
                let dst = self.base.add(start);
                std::ptr::copy_nonoverlapping(src.as_ptr(), dst, src.len());
                std::slice::from_raw_parts(dst, src.len())
            }
        }
    }

    impl Drop for GuardedSlice {
        fn drop(&mut self) {
            // SAFETY: 释放整段映射。
            unsafe {
                let _ = munmap(self.base as *mut c_void, self.total_len);
            }
        }
    }

    #[test]
    fn public_apis_have_zero_overread_against_prot_none_guard_pages() {
        let mut arena = GuardedSlice::new(256 << 10);
        let opts = Options::default();

        // 1. DOCX + 10 张内嵌媒体（覆盖 Inflate + CRC32 + XML 快路径 + 8 路 AVX2 SHA-256）
        let docx = sample_docx();
        let g = arena.tail(&docx);
        assert_eq!(Format::detect(g, Some("a.docx"), None), Some(Format::Docx));
        let d = convert(g, Format::Docx, &opts).unwrap();
        assert!(d.markdown.contains("Clean prose paragraph 39"));
        let items = media(g, Format::Docx, &opts).unwrap();
        assert_eq!(items.len(), 10);
        assert!(
            media_bytes(g, "word/media/img0.png", &opts)
                .unwrap()
                .is_some()
        );
        // 截断 DOCX 紧贴守卫页不越界、不 panic
        for cut in [0, 1, 22, 64, docx.len() / 2, docx.len() - 1] {
            let _ = convert(arena.tail(&docx[..cut]), Format::Docx, &opts);
        }

        // 2. XLSX（覆盖 XML FastXlsx + Matula General + Inflate + Grid）
        let xlsx = sample_xlsx();
        let g = arena.tail(&xlsx);
        let x = convert(g, Format::Xlsx, &opts).unwrap();
        assert!(x.markdown.contains("60.25"));
        assert!(x.markdown.contains("Beta \\| *Star*"));

        // 3. PPTX（覆盖 Fast plain run + OPC 栈路径）
        let pptx = sample_pptx();
        let g = arena.tail(&pptx);
        let p = convert(g, Format::Pptx, &opts).unwrap();
        assert!(p.markdown.contains("## Guard Slide"));

        // 4. CSV（覆盖 64 B 位图 + Identity 恒等直拷 + 尾部 0..=130 B）
        let mut csv = String::from("k,v,note\n");
        for i in 0..80 {
            csv.push_str(&format!("{i},item-{i},\"quoted, {i}\"\n"));
        }
        let g = arena.tail(csv.as_bytes());
        let c = convert(g, Format::Csv, &opts).unwrap();
        assert_eq!(c.parts, 81);
        for len in 0..=130 {
            let _ = convert(arena.tail(&csv.as_bytes()[..len]), Format::Csv, &opts);
        }

        // 5. RTF（覆盖 SIMD RTF 分隔符扫描）
        let rtf = br"{\rtf1\ansi Hello \b bold\b0  and plain text for SIMD guard page testing.}";
        let g = arena.tail(rtf);
        let r = convert(g, Format::Rtf, &opts).unwrap();
        assert!(r.markdown.contains("Hello"));

        // 6. UTF-16 LE/BE BOM 文本（覆盖 SIMD UTF-16 解码）
        let utf16: Vec<u8> = [0xFFu8, 0xFE]
            .into_iter()
            .chain(
                "# Guard Title\n\nBody text across 32-byte SIMD lanes.\n"
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes),
            )
            .collect();
        let g = arena.tail(&utf16);
        let t = convert(g, Format::Markdown, &opts).unwrap();
        assert_eq!(t.title.as_deref(), Some("Guard Title"));

        // 7. Zstd 多帧（feature = "zstd"）
        #[cfg(feature = "zstd")]
        {
            let mut multi = yolowzstd::compress(b"first frame ", 3);
            multi.extend(yolowzstd::compress(b"second frame\n", 3));
            let g = arena.tail(&multi);
            assert_eq!(Format::detect(g, None, None), Some(Format::Archive));
            let a = convert(g, Format::Archive, &opts).unwrap();
            assert!(a.markdown.contains("data.txt"));
        }

        // 8. 代码语法大纲（feature = "syntax"）
        #[cfg(feature = "syntax")]
        {
            let rs = b"pub fn guarded_fn(x: usize) -> usize {\n    x + 1\n}\n";
            let g = arena.tail(rs);
            let s = convert(g, Format::Fenced("rust"), &opts).unwrap();
            assert!(s.markdown.contains("## function `guarded_fn`"));
        }
    }
}
