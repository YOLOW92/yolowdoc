//! 文本家族：纯文本和轻量标记原样输出，结构化文本放进代码块，Markdown 取标题后原样输出。
//! 这些格式本身就是给人读的，转换只做换行统一和预算控制，不重新排版。

use std::borrow::Cow;
#[cfg(feature = "syntax")]
use std::fmt::Write as _;

use crate::{Converted, Error, Format, Options, budget, check_deadline, hw};

#[inline]
fn count_lines(s: &str) -> usize {
    if s.is_empty() {
        return 0;
    }
    hw::scan::count_byte(s.as_bytes(), b'\n') + usize::from(!s.ends_with('\n'))
}

pub(crate) fn convert(text: &str, format: Format, opts: &Options<'_>) -> Result<Converted, Error> {
    check_deadline(opts)?;
    let text = normalize(text);
    let title = match format {
        Format::Markdown => markdown_title(&text),
        _ => None,
    };
    let (markdown, parts, metadata) = match format {
        Format::Fenced(lang) => {
            // 预算充足时直接借用 `text`，避免整份源代码多拷贝一次；截断前保留原行数以便回退分支与未截断口径一致
            let (body_cow, whole, raw_lines): (Cow<'_, str>, bool, Option<usize>) =
                if text.len() <= budget::left() {
                    let ok = budget::spend(text.len());
                    (text, ok, None)
                } else {
                    let lines = count_lines(&text);
                    let mut owned = text.into_owned();
                    let ok = budget::clip(&mut owned);
                    (Cow::Owned(owned), ok, Some(lines))
                };
            let body: &str = &body_cow;
            let mut out = String::with_capacity(body.len() + 64);
            #[cfg(feature = "syntax")]
            {
                // 被预算截断的代码不解析：半截文件的结构不可信
                let outline = if whole {
                    yolowsyntax::outline(lang, body)
                } else {
                    None
                };
                match outline {
                    Some(o) => {
                        let sym_parts = o.symbols.len();
                        sections_into(&mut out, lang, body, &o);
                        let meta = code_metadata(lang, &o);
                        (out, sym_parts, meta)
                    }
                    None => {
                        fence_into(&mut out, lang, body);
                        (
                            out,
                            raw_lines.unwrap_or_else(|| count_lines(body)),
                            Vec::new(),
                        )
                    }
                }
            }
            #[cfg(not(feature = "syntax"))]
            {
                let _ = whole;
                fence_into(&mut out, lang, body);
                (
                    out,
                    raw_lines.unwrap_or_else(|| count_lines(body)),
                    Vec::new(),
                )
            }
        }
        _ => {
            let default_parts = count_lines(&text);
            let mut body = text.into_owned();
            budget::clip(&mut body);
            if !body.is_empty() && !body.ends_with('\n') {
                body.push('\n');
            }
            (body, default_parts, Vec::new())
        }
    };
    Ok(Converted {
        markdown,
        title,
        metadata,
        parts,
        ..Default::default()
    })
}

/// 代码文件按顶层函数和类分段：每段一个标题加一个代码块，切块时可以按标题切。
#[cfg(feature = "syntax")]
fn sections_into(out: &mut String, lang: &str, body: &str, outline: &yolowsyntax::Outline) {
    for section in &outline.sections {
        let text = body.get(section.start..section.end).unwrap_or("");
        let text = text.trim_start_matches('\n').trim_end();
        if text.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        if let Some(title) = &section.title {
            out.push_str("## ");
            let clean: Cow<'_, str> = if title.as_bytes().contains(&b'`') {
                Cow::Owned(title.replace('`', ""))
            } else {
                Cow::Borrowed(title.as_str())
            };
            match clean.split_once(' ') {
                Some((label, name)) => {
                    out.push_str(label);
                    out.push_str(" `");
                    out.push_str(name);
                    out.push_str("`\n\n");
                }
                None => {
                    out.push_str(&clean);
                    out.push_str("\n\n");
                }
            }
        }
        fence_into(out, lang, text);
    }
}

/// 元数据里每种列表最多放这么多项，超出的写总数。
#[cfg(feature = "syntax")]
const MAX_LISTED: usize = 200;

#[cfg(feature = "syntax")]
fn code_metadata(lang: &str, outline: &yolowsyntax::Outline) -> Vec<(String, String)> {
    use yolowsyntax::SymbolKind as K;
    let names = |want: &dyn Fn(K) -> bool| -> Vec<&str> {
        let is_named = |s: &&yolowsyntax::Symbol| want(s.kind) && !s.name.is_empty();
        outline
            .symbols
            .iter()
            .filter(is_named)
            .map(|s| s.name.as_str())
            .collect()
    };
    let functions = names(&|k| matches!(k, K::Function | K::Method));
    let classes = names(&|k| {
        matches!(
            k,
            K::Class | K::Struct | K::Enum | K::Interface | K::Trait | K::Type
        )
    });
    let imports: Vec<&str> = outline.imports.iter().map(String::as_str).collect();
    let mut out = vec![("language".to_string(), lang.to_string())];
    for (key, list) in [
        ("functions", functions),
        ("classes", classes),
        ("imports", imports),
    ] {
        if !list.is_empty() {
            let mut value = list[..list.len().min(MAX_LISTED)].join(", ");
            if list.len() > MAX_LISTED {
                let _ = write!(value, " (+{} more)", list.len() - MAX_LISTED);
            }
            out.push((key.to_string(), value));
        }
    }
    out
}

/// 去掉 BOM，换行统一成 `\n`。
fn normalize(text: &str) -> Cow<'_, str> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if memchr::memchr(b'\r', text.as_bytes()).is_some() {
        let mut out = String::with_capacity(text.len());
        let b = text.as_bytes();
        let mut i = 0usize;
        while let Some(k) = memchr::memchr(b'\r', &b[i..]) {
            out.push_str(&text[i..i + k]);
            out.push('\n');
            i += k + 1;
            if b.get(i) == Some(&b'\n') {
                i += 1;
            }
        }
        out.push_str(&text[i..]);
        Cow::Owned(out)
    } else {
        Cow::Borrowed(text)
    }
}

/// 写一个代码块。围栏比内容里最长的反引号串多一个（CommonMark 的规则），内容里有 ``` 也不会提前结束。
pub(crate) fn fence_into(out: &mut String, lang: &str, body: &str) {
    let bytes = body.as_bytes();
    let longest = if let Some(first) = memchr::memchr(b'`', bytes) {
        let mut max_run = 0usize;
        let mut i = first;
        while i < bytes.len() {
            let mut run = 0usize;
            while i < bytes.len() && bytes[i] == b'`' {
                run += 1;
                i += 1;
            }
            if run > max_run {
                max_run = run;
            }
            match memchr::memchr(b'`', &bytes[i..]) {
                Some(k) => i += k,
                None => break,
            }
        }
        max_run
    } else {
        0
    };
    let n = (longest + 1).max(3);
    const BACKTICKS: &str = "````````````````";
    let push_fence = |out: &mut String| {
        if n <= BACKTICKS.len() {
            out.push_str(&BACKTICKS[..n]);
        } else {
            for _ in 0..n {
                out.push('`');
            }
        }
    };
    push_fence(out);
    out.push_str(lang);
    out.push('\n');
    out.push_str(body);
    if !body.is_empty() && !body.ends_with('\n') {
        out.push('\n');
    }
    push_fence(out);
    out.push('\n');
}

/// Markdown 的标题：front matter 的 `title:`，否则代码块之外第一个一级标题。
fn markdown_title(text: &str) -> Option<String> {
    if let Some(rest) = text.strip_prefix("---\n")
        && let Some(end) = rest.find("\n---")
    {
        for line in rest[..end].lines() {
            if let Some(v) = line.strip_prefix("title:") {
                let v = v.trim().trim_matches(|c| c == '"' || c == '\'').trim();
                if !v.is_empty() {
                    return Some(v.to_owned());
                }
            }
        }
    }
    let mut in_code = false;
    for line in text.lines() {
        let t = line.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            in_code = !in_code;
        } else if !in_code && let Some(h) = t.strip_prefix("# ") {
            let h = h.trim().trim_end_matches('#').trim();
            if !h.is_empty() {
                return Some(h.to_owned());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(text: &str, format: Format) -> Converted {
        convert(text, format, &Options::default()).unwrap()
    }

    #[test]
    fn plain_text_stays_as_is_with_unified_newlines() {
        let d = run("\u{feff}a *b*\r\nc\rd", Format::Text);
        assert_eq!(d.markdown, "a *b*\nc\nd\n");
        assert_eq!(d.parts, 3);
        assert_eq!(run("", Format::Text).markdown, "");
    }

    #[test]
    fn structured_text_goes_into_a_fence_longer_than_its_backticks() {
        assert_eq!(
            run("a: 1", Format::Fenced("yaml")).markdown,
            "```yaml\na: 1\n```\n"
        );
        assert_eq!(
            run("x ```` y\n", Format::Fenced("toml")).markdown,
            "`````toml\nx ```` y\n`````\n"
        );
    }

    #[test]
    fn markdown_title_comes_from_front_matter_then_first_heading() {
        let t = |s| run(s, Format::Markdown).title;
        assert_eq!(t("---\ntitle: \"Hi\"\n---\n# Other"), Some("Hi".into()));
        assert_eq!(t("intro\n\n# Head #\n"), Some("Head".into()));
        assert_eq!(t("```\n# not\n```\n## two"), None);
        let d = run("# A\n\nbody", Format::Markdown);
        assert_eq!(d.markdown, "# A\n\nbody\n");
    }

    #[cfg(feature = "syntax")]
    #[test]
    fn python_is_split_by_function_and_class() {
        let out = run(
            "import os\n\n# says hi\ndef hi():\n    return 1\n\nclass A:\n    def m(self):\n        pass\n",
            Format::Fenced("python"),
        );
        assert_eq!(
            out.markdown,
            "```python\nimport os\n```\n\n## function `hi`\n\n```python\n# says hi\ndef hi():\n    return 1\n```\n\n## class `A`\n\n```python\nclass A:\n    def m(self):\n        pass\n```\n"
        );
        let get = |k: &str| {
            out.metadata
                .iter()
                .find(|(a, _)| a == k)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("language"), Some("python"));
        assert_eq!(get("functions"), Some("hi, m"));
        assert_eq!(get("classes"), Some("A"));
        assert_eq!(get("imports"), Some("import os"));
    }

    #[test]
    fn code_without_symbols_stays_one_block() {
        let out = run("x = 1\n", Format::Fenced("python"));
        assert_eq!(out.markdown, "```python\nx = 1\n```\n");

        // 预算截断时，Format::Fenced 的 parts 计数与 Format::Text 保持一致（按截断前原行数统计）
        let src = "a: 1\n".repeat(100);
        let mut opts = Options::default();
        opts.limits.max_output_bytes = 50;
        let txt = crate::convert_text(&src, Format::Text, &opts).unwrap();
        let yaml = crate::convert_text(&src, Format::Fenced("yaml"), &opts).unwrap();
        assert_eq!(yaml.parts, txt.parts);
        assert_eq!(yaml.parts, 100);
    }

    #[cfg(feature = "syntax")]
    #[test]
    fn syntax_021_splits_rust_typescript_go_and_c_and_respects_budget() {
        let rust_src = "use std::fmt;\n\npub struct Point { x: i32 }\n\npub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n";
        let rs = run(rust_src, Format::Fenced("rust"));
        assert!(rs.markdown.contains("## struct `Point`"), "{}", rs.markdown);
        assert!(rs.markdown.contains("## function `add`"), "{}", rs.markdown);

        let go_src = "package main\n\nimport \"fmt\"\n\ntype User struct { Name string }\n\nfunc Greet(u User) { fmt.Println(u.Name) }\n";
        let go = run(go_src, Format::Fenced("go"));
        assert!(
            go.markdown.contains("## function `Greet`"),
            "{}",
            go.markdown
        );

        let ts_src = "import { x } from './m';\n\nexport class Service {\n  run(): number { return 1; }\n}\n\nexport function helper(): void {}\n";
        let ts = run(ts_src, Format::Fenced("typescript"));
        assert!(
            ts.markdown.contains("## class `Service`"),
            "{}",
            ts.markdown
        );
        assert!(
            ts.markdown.contains("## function `helper`"),
            "{}",
            ts.markdown
        );

        let c_src = "#include <stdio.h>\n\nint square(int x) {\n    return x * x;\n}\n";
        let c_out = run(c_src, Format::Fenced("c"));
        assert!(
            c_out.markdown.contains("## function `square`"),
            "{}",
            c_out.markdown
        );

        // 超出输出预算时截断并安全退回，不 panic
        let big_rs = "pub fn f() { let _ = 1; }\n".repeat(400);
        let mut opts = Options::default();
        opts.limits.max_output_bytes = 512;
        let capped = crate::convert_text(&big_rs, Format::Fenced("rust"), &opts).unwrap();
        assert!(
            capped.markdown.len() <= 512,
            "len={}",
            capped.markdown.len()
        );
    }
}
