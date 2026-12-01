//! 正文（`w:body`、脚注、文本框、表格单元格）的遍历：段落、文字块、表格（ECMA-376 17.3、17.4）。

use std::borrow::Cow;

use super::Ctx;
use super::math;
use super::symbol::symbol_char;
use super::table::table;
use crate::hw::scan;
use crate::md::{Block, escape, escape_into, squeeze, squeeze_into};
use crate::xml::{Attrs, Reader, Tok, local_name};
use crate::{Error, check_deadline};

/// 一段行内文字和它的格式。`raw` 的是已经拼好的 Markdown（图片、公式、脚注引用），不再转义。
#[derive(Debug, Clone, Default)]
struct Seg<'a> {
    text: Cow<'a, str>,
    bold: bool,
    italic: bool,
    link: Option<String>,
    raw: bool,
}

/// 读一个容器元素（刚读到它的开始标签）里的块，直到它结束。
pub(super) fn container(r: &mut Reader<'_>, ctx: &mut Ctx<'_>) -> Result<Vec<Block>, Error> {
    let mut blocks = Vec::new();
    let mut depth = 1;
    let mut count = 0u32;
    loop {
        if depth == 1
            && ctx.default_is_plain
            && let Some(text) =
                r.try_fast_plain_para(b"<w:p", b"<w:r", b"<w:t", b"</w:t></w:r></w:p>")
        {
            count += 1;
            if count.is_multiple_of(256) {
                check_deadline(ctx.opts)?;
            }
            push_fast_plain_para(text, &mut blocks);
            continue;
        }
        let Some(t) = r.next()? else { break };
        match t {
            Tok::Start(name, a) => match local_name(name) {
                "p" => {
                    count += 1;
                    if count.is_multiple_of(256) {
                        check_deadline(ctx.opts)?;
                    }
                    paragraph(r, ctx, &mut blocks)?;
                }
                "tbl" => blocks.extend(table(r, ctx)?),
                "del" | "moveFrom" | "sectPr" | "Fallback" => r.skip()?,
                "oMathPara" | "oMath" => {
                    let node = math::Node::read(r, local_name(name))?;
                    blocks.push(Block::Raw(format!("$$\n{}\n$$", node.latex().trim())));
                }
                _ => {
                    let _ = a;
                    depth += 1;
                }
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
    Ok(blocks)
}

#[inline]
fn push_fast_plain_para(text: &str, out: &mut Vec<Block>) {
    if text.is_empty() {
        return;
    }
    if scan::is_clean_plain_prose(text.as_bytes()) {
        out.push(Block::Para(text.to_owned()));
        return;
    }
    let mut s = single_plain_squeezed(text);
    if s.is_empty() {
        return;
    }
    if s.as_bytes().contains(&b'\n') {
        s = s.replace('\n', "\\\n");
    }
    out.push(Block::Para(s));
}

#[derive(Default)]
struct ParaProps<'a> {
    style: Option<Cow<'a, str>>,
    num: Option<(Cow<'a, str>, u8)>,
    outline: Option<u8>,
}

fn paragraph_props<'a>(r: &mut Reader<'a>, p: &mut ParaProps<'a>) -> Result<(), Error> {
    let mut depth = 1;
    let mut num_id: Option<Cow<'a, str>> = None;
    let mut ilvl = 0u8;
    while let Some(t) = r.next()? {
        match t {
            Tok::Start(name, a) => match local_name(name) {
                "rPr" | "pPrChange" | "sectPr" => r.skip()?,
                local => {
                    depth += 1;
                    match local {
                        "pStyle" => p.style = a.get("val"),
                        "numId" => num_id = a.get("val"),
                        "ilvl" => ilvl = a.get("val").and_then(|v| v.parse().ok()).unwrap_or(0),
                        "outlineLvl" => p.outline = a.get("val").and_then(|v| v.parse().ok()),
                        _ => {}
                    }
                }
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
    if let Some(id) = num_id {
        p.num = Some((id, ilvl));
    }
    Ok(())
}

/// 读一个段落，产出的块（通常一个；段落里的文本框、行内的表格另成块）追加到 `out`。
pub(super) fn paragraph<'a>(
    r: &mut Reader<'a>,
    ctx: &mut Ctx<'_>,
    out: &mut Vec<Block>,
) -> Result<(), Error> {
    if ctx.default_is_plain
        && let Some(text) = r.try_fast_plain_run(b"<w:r", b"<w:t", b"</w:t></w:r></w:p>")
    {
        push_fast_plain_para(text, out);
        return Ok(());
    }
    let mut props = ParaProps::default();
    let mut segs: Vec<Seg<'a>> = Vec::new();
    let mut extra = Vec::new();
    let mut links: Vec<(usize, Option<String>)> = Vec::new();
    let mut depth = 1usize;
    while let Some(t) = r.next()? {
        match t {
            Tok::Start(name, a) => match local_name(name) {
                "pPr" => paragraph_props(r, &mut props)?,
                "r" => {
                    let link = links.last().and_then(|l| l.1.clone());
                    run(r, ctx, &mut segs, &mut extra, link)?;
                }
                "hyperlink" => {
                    depth += 1;
                    links.push((depth, hyperlink_target(ctx, &a)));
                }
                "oMath" | "oMathPara" => {
                    let node = math::Node::read(r, local_name(name))?;
                    let tex = node.latex();
                    let tex = tex.trim();
                    if !tex.is_empty() {
                        segs.push(Seg {
                            text: Cow::Owned(format!("${tex}$")),
                            raw: true,
                            ..Seg::default()
                        });
                    }
                }
                "del" | "moveFrom" | "Fallback" => r.skip()?,
                _ => depth += 1,
            },
            Tok::End(_) => {
                if links.last().is_some_and(|l| l.0 == depth) {
                    links.pop();
                }
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            Tok::Text(_) => {}
        }
    }
    finish_paragraph(ctx, props, &segs, out);
    if !extra.is_empty() {
        out.extend(extra);
    }
    Ok(())
}

fn hyperlink_target(ctx: &Ctx<'_>, a: &Attrs<'_>) -> Option<String> {
    if let Some(id) = a.get("id") {
        let rel = ctx.rels.get(&id)?;
        if rel.external {
            let anchor = a.get("anchor").map(|x| format!("#{x}")).unwrap_or_default();
            return Some(format!("{}{anchor}", rel.target));
        }
    }
    None
}

fn on(a: &Attrs<'_>) -> bool {
    a.get("val")
        .is_none_or(|v| !matches!(v.as_ref(), "0" | "false" | "off" | "none"))
}

/// 一个文字块 `w:r`：格式、文字、换行、脚注引用、图片、文本框。
fn run<'a>(
    r: &mut Reader<'a>,
    ctx: &mut Ctx<'_>,
    segs: &mut Vec<Seg<'a>>,
    extra: &mut Vec<Block>,
    link: Option<String>,
) -> Result<(), Error> {
    let mut bold = false;
    let mut italic = false;
    let mut text: Option<Cow<'a, str>> = None;
    let mut depth = 1;
    let mut in_rpr = false;
    let mut symbol_font = false;

    let append_cow = |dst: &mut Option<Cow<'a, str>>, piece: Cow<'a, str>| {
        if piece.is_empty() {
            return;
        }
        match dst {
            None => *dst = Some(piece),
            Some(existing) => existing.to_mut().push_str(&piece),
        }
    };
    let append_char = |dst: &mut Option<Cow<'a, str>>, ch: char| match dst {
        None => {
            let mut s = String::with_capacity(4);
            s.push(ch);
            *dst = Some(Cow::Owned(s));
        }
        Some(existing) => existing.to_mut().push(ch),
    };
    let flush = |text: &mut Option<Cow<'a, str>>,
                 segs: &mut Vec<Seg<'a>>,
                 bold,
                 italic,
                 link: &Option<String>,
                 symbol: bool| {
        if let Some(mut t) = text.take()
            && !t.is_empty()
        {
            if symbol {
                t = Cow::Owned(
                    t.chars()
                        .map(|c| symbol_char("Symbol", c as u32).unwrap_or(c))
                        .collect(),
                );
            }
            segs.push(Seg {
                text: t,
                bold,
                italic,
                link: link.clone(),
                raw: false,
            });
        }
    };
    while let Some(t) = r.next()? {
        match t {
            Tok::Start(name, a) => {
                let local = local_name(name);
                match local {
                    "t" => {
                        let piece = r.text_until_end_cow()?;
                        append_cow(&mut text, piece);
                    }
                    "rPrChange" | "instrText" | "delText" | "delInstrText" | "Fallback" => {
                        r.skip()?
                    }
                    "drawing" | "pict" | "object" => {
                        flush(&mut text, segs, bold, italic, &link, symbol_font);
                        drawing(r, ctx, segs, extra)?;
                    }
                    _ => {
                        depth += 1;
                        match local {
                            "rPr" => in_rpr = true,
                            "b" if in_rpr => bold = on(&a),
                            "i" if in_rpr => italic = on(&a),
                            "rFonts" if in_rpr => {
                                symbol_font = a
                                    .get("ascii")
                                    .or_else(|| a.get("hAnsi"))
                                    .is_some_and(|f| f.eq_ignore_ascii_case("symbol"));
                            }
                            "tab" | "ptab" if !in_rpr => append_char(&mut text, ' '),
                            "br" | "cr" => {
                                if a.get("type").is_none_or(|t| t == "textWrapping") {
                                    append_char(&mut text, '\n');
                                }
                            }
                            "noBreakHyphen" => append_char(&mut text, '-'),
                            "sym" => {
                                let font = a.get("font").unwrap_or_default();
                                if let Some(c) = a
                                    .get("char")
                                    .and_then(|c| u32::from_str_radix(&c, 16).ok())
                                    .and_then(|c| symbol_char(&font, c))
                                {
                                    append_char(&mut text, c);
                                }
                            }
                            "footnoteReference" | "endnoteReference" => {
                                flush(&mut text, segs, bold, italic, &link, symbol_font);
                                if let Some(id) = a.get("id") {
                                    let label = ctx.note_label(local == "endnoteReference", &id);
                                    segs.push(Seg {
                                        text: Cow::Owned(format!("[^{label}]")),
                                        raw: true,
                                        ..Seg::default()
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            Tok::End(name) => {
                if local_name(name) == "rPr" {
                    in_rpr = false;
                }
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            Tok::Text(_) => {}
        }
    }
    flush(&mut text, segs, bold, italic, &link, symbol_font);
    Ok(())
}

/// 图（DrawingML 的 `w:drawing`、VML 的 `w:pict`）：替代文字和图片路径；里面的文本框另成块。
fn drawing(
    r: &mut Reader<'_>,
    ctx: &mut Ctx<'_>,
    segs: &mut Vec<Seg<'_>>,
    extra: &mut Vec<Block>,
) -> Result<(), Error> {
    let mut alt = String::new();
    let mut target = None;
    let mut depth = 1;
    while let Some(t) = r.next()? {
        match t {
            Tok::Start(name, a) => match local_name(name) {
                "docPr" | "cNvPr" => {
                    if alt.is_empty() {
                        alt = a
                            .get("descr")
                            .or_else(|| a.get("title"))
                            .unwrap_or_default()
                            .into_owned();
                    }
                    depth += 1;
                }
                "blip" | "imagedata" => {
                    let id = a.get("embed").or_else(|| a.get("id"));
                    if target.is_none() {
                        target = id
                            .and_then(|id| ctx.rels.get(&id))
                            .map(|rel| rel.target.clone());
                    }
                    if alt.is_empty()
                        && let Some(t) = a.get("title")
                    {
                        alt = t.into_owned();
                    }
                    depth += 1;
                }
                "txbxContent" => extra.extend(container(r, ctx)?),
                "Fallback" => r.skip()?,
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
    if let Some(src) = target {
        let alt = squeeze(&alt.replace(['[', ']', '\n'], " "));
        segs.push(Seg {
            text: Cow::Owned(format!("![{}]({})", escape(&alt), src.replace(' ', "%20"))),
            raw: true,
            ..Seg::default()
        });
    }
    Ok(())
}

/// 把行内片段拼成 Markdown：相邻同格式的片段合并，强调记号贴着文字（空白移到记号外面）。
fn inline(segs: &[Seg<'_>], plain: bool) -> String {
    let mut out = String::new();
    let mut i = 0;
    let mut buf = String::new();
    while i < segs.len() {
        let s = &segs[i];
        let mut j = i + 1;
        buf.clear();
        if s.raw {
            buf.push_str(&s.text);
        } else {
            escape_into(&mut buf, &s.text);
        }
        while j < segs.len()
            && !segs[j].raw
            && !s.raw
            && segs[j].bold == s.bold
            && segs[j].italic == s.italic
            && segs[j].link == s.link
        {
            escape_into(&mut buf, &segs[j].text);
            j += 1;
        }
        let marks = if plain || s.raw {
            ""
        } else {
            match (s.bold, s.italic) {
                (true, true) => "***",
                (true, false) => "**",
                (false, true) => "*",
                _ => "",
            }
        };
        let core = buf.trim();
        let lead = &buf[..buf.len() - buf.trim_start().len()];
        let trail = &buf[buf.trim_end().len()..];
        let has_link = s.link.as_ref().filter(|_| !plain && !core.is_empty());
        out.push_str(lead);
        if let Some(url) = has_link {
            out.push('[');
            if core.is_empty() || marks.is_empty() || core.as_bytes().contains(&b'\n') {
                out.push_str(core);
            } else {
                out.push_str(marks);
                out.push_str(core);
                out.push_str(marks);
            }
            out.push_str("](");
            if url.as_bytes().iter().any(|&b| b == b' ' || b == b')') {
                out.push_str(&url.replace(' ', "%20").replace(')', "%29"));
            } else {
                out.push_str(url);
            }
            out.push(')');
        } else if core.is_empty() || marks.is_empty() || core.as_bytes().contains(&b'\n') {
            out.push_str(core);
        } else {
            out.push_str(marks);
            out.push_str(core);
            out.push_str(marks);
        }
        out.push_str(trail);
        i = j;
    }
    out
}

/// 单纯文本片段单遍直出快路径（无格式/无链接/非 raw）：省去 `inline` 临时缓冲与多余分配。
#[inline]
fn single_plain_squeezed(s: &str) -> String {
    if scan::is_clean_plain_prose(s.as_bytes()) {
        return s.to_owned();
    }
    if scan::find_md_escape(s.as_bytes()).is_none() {
        return squeeze(s);
    }
    let mut esc = String::with_capacity(s.len() + 8);
    escape_into(&mut esc, s);
    let mut out = String::with_capacity(esc.len());
    squeeze_into(&mut out, &esc);
    out
}

fn finish_paragraph(
    ctx: &mut Ctx<'_>,
    props: ParaProps<'_>,
    segs: &[Seg<'_>],
    out: &mut Vec<Block>,
) {
    if segs.is_empty() {
        return;
    }
    let style = props.style.as_deref().or(ctx.default_style.as_deref());
    let level = match props.outline {
        Some(o) if o < 9 => Some(o + 1),
        _ => style.and_then(|s| ctx.styles.heading_level(s)),
    };
    let fast_plain = segs.len() == 1
        && !segs[0].raw
        && !segs[0].bold
        && !segs[0].italic
        && segs[0].link.is_none();

    if let Some(level) = level {
        let mut text = if fast_plain {
            single_plain_squeezed(&segs[0].text)
        } else {
            squeeze(&inline(segs, true))
        };
        if text.as_bytes().contains(&b'\n') {
            text = text.replace('\n', " ");
        }
        if !text.is_empty() {
            out.push(Block::Heading(level.min(6), text));
        }
        return;
    }
    let mut text = if fast_plain {
        single_plain_squeezed(&segs[0].text)
    } else {
        squeeze(&inline(segs, false))
    };
    if text.is_empty() {
        return;
    }
    if text.as_bytes().contains(&b'\n') {
        text = text.replace('\n', "\\\n");
    }
    let num: Option<(&str, u8)> = match &props.num {
        Some((id, lvl)) => Some((id.as_ref(), *lvl)),
        None => style.and_then(|s| ctx.styles.numbering(s)),
    };
    if let Some((id, ilvl)) = num
        && let Some((ordered, number)) = ctx.numbering.next(id, ilvl)
    {
        out.push(Block::Item {
            level: ilvl.min(8),
            ordered,
            number,
            text,
        });
        return;
    }
    out.push(Block::Para(text));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(text: &'static str, bold: bool, italic: bool) -> Seg<'static> {
        Seg {
            text: Cow::Borrowed(text),
            bold,
            italic,
            ..Seg::default()
        }
    }

    #[test]
    fn merges_runs_and_keeps_spaces_outside_emphasis() {
        let s = [
            seg("Hello ", false, false),
            seg("bold ", true, false),
            seg("text", true, false),
            seg(" and *star*", false, true),
        ];
        assert_eq!(inline(&s, false), "Hello **bold text** *and \\*star\\**");
        assert_eq!(inline(&s, true), "Hello bold text and \\*star\\*");
        let link = Seg {
            text: Cow::Borrowed("site"),
            link: Some("https://e.com/a b".into()),
            ..Seg::default()
        };
        assert_eq!(inline(&[link], false), "[site](https://e.com/a%20b)");
    }
}
