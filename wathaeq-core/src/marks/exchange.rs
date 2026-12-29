// SPDX-License-Identifier: MPL-2.0
//! Interchange of sticky notes and text markup in PDF user space.
use super::*;
mod web;
use crate::publication::traced;
use hayro_syntax::reader::{Reader, ReaderContext, ReaderExt};
use std::fmt::Write;
pub use web::export_web;

/// Maximum size of an interchange file, on disk.
pub const MAX_BYTES: usize = 16 * 1024 * 1024;
const TYPES: [(&str, MarkKind); 5] = [
    ("text", MarkKind::Note),
    ("highlight", MarkKind::Highlight),
    ("underline", MarkKind::Underline),
    ("strikeout", MarkKind::StrikeOut),
    ("squiggly", MarkKind::Squiggly),
];
fn bad() -> Error {
    Error::InvalidPdf("invalid or unsupported comment file".into())
}

pub(crate) fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\n', "&#10;")
        .replace('\t', "&#9;")
}
pub(crate) fn hex(s: &str) -> String {
    let mut out = String::from("<FEFF");
    for c in s.encode_utf16() {
        write!(out, "{c:04X}").unwrap();
    }
    out.push('>');
    out
}
fn numbers(v: impl Iterator<Item = f64>, sep: &str) -> String {
    v.map(|n| format!("{n:.6}")).collect::<Vec<_>>().join(sep)
}

/// Export the supported top-level annotations in display order.
pub fn export(rows: &[Mark], fdf: bool) -> Result<Vec<u8>> {
    traced(if fdf { "fdf" } else { "xfdf" }, "export", || {
        export_pdf_comments(rows, fdf)
    })
}

fn export_pdf_comments(rows: &[Mark], fdf: bool) -> Result<Vec<u8>> {
    let mut out = String::from(if fdf {
        "%FDF-1.2\n1 0 obj\n<< /FDF << /Annots [\n"
    } else {
        r#"<?xml version="1.0" encoding="UTF-8"?><xfdf xmlns="http://ns.adobe.com/xfdf/" xml:space="preserve"><annots>"#
    });
    let mut count = 0;
    for m in rows
        .iter()
        .filter(|m| TYPES.iter().any(|(_, k)| *k == m.kind) && m.answers.is_none())
    {
        if m.quads.is_empty() {
            return Err(bad());
        }
        let sep = if fdf { " " } else { "," };
        let rect = numbers(quads_bounds(&m.quads).into_iter(), sep);
        let points = numbers(m.quads.iter().flatten().copied(), sep);
        let [r, g, b] = m.color.unwrap_or([255, 226, 102]);
        let page = m.page;
        if fdf {
            let subtype = std::str::from_utf8(m.kind.subtype()).unwrap();
            let color = numbers([r, g, b].into_iter().map(|v| f64::from(v) / 255.), sep);
            write!(out,"<< /Type /Annot /Subtype /{subtype} /Page {page} /Rect [{rect}] /C [{color}] /T {} /Contents {} /M {} /F 4",hex(&m.author),hex(&m.text),hex(&m.date)).unwrap();
            if m.kind != MarkKind::Note {
                write!(out, " /QuadPoints [{points}]").unwrap();
            }
            out.push_str(" >>\n");
        } else {
            let tag = TYPES.iter().find(|(_, k)| *k == m.kind).ok_or_else(bad)?.0;
            write!(out,r##"<{tag} page="{page}" rect="{rect}" color="#{r:02X}{g:02X}{b:02X}" flags="print" title="{}" date="{}""##,escape(&m.author),escape(&m.date)).unwrap();
            if m.kind != MarkKind::Note {
                write!(out, r#" coords="{points}""#).unwrap();
            }
            write!(out, "><contents>{}</contents></{tag}>", escape(&m.text)).unwrap();
        }
        count += 1;
        if out.len() > MAX_BYTES - 100 {
            return Err(bad());
        }
    }
    if count == 0 {
        return Err(bad());
    }
    out.push_str(if fdf {
        "] >> >>\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF\n"
    } else {
        "</annots></xfdf>"
    });
    tracing::debug!(count, fdf, "exported comments");
    Ok(out.into_bytes())
}

type Batch = Vec<(usize, NewMark)>;
fn xfdf(data: &[u8]) -> Option<Batch> {
    let doc = roxmltree::Document::parse_with_options(
        std::str::from_utf8(data)
            .ok()?
            .trim_start_matches('\u{feff}'),
        roxmltree::ParsingOptions {
            nodes_limit: 100_000,
            ..Default::default()
        },
    )
    .ok()?;
    let root = doc.root_element();
    if !root.has_tag_name("xfdf") {
        return None;
    }
    let list = root.children().find(|n| n.has_tag_name("annots"))?;
    let mut rows = vec![];
    for n in list.children().filter(|n| n.is_element()) {
        let Some(&(_, kind)) = TYPES.iter().find(|(tag, _)| n.has_tag_name(*tag)) else {
            continue;
        };
        if n.has_attribute("inreplyto") {
            continue;
        }
        let page = n.attribute("page")?.parse().ok()?;
        let color = match n.attribute("color") {
            None => [255, 226, 102],
            Some(s) => {
                let s = s.strip_prefix('#')?;
                if s.len() != 6 {
                    return None;
                }
                let [_, r, g, b] = u32::from_str_radix(s, 16).ok()?.to_be_bytes();
                [r, g, b]
            }
        };
        let coords = if kind == MarkKind::Note {
            None
        } else {
            n.attribute("coords")
        };
        let v = coords
            .or_else(|| n.attribute("rect"))?
            .split(|c: char| c == ',' || c.is_ascii_whitespace())
            .filter(|s| !s.is_empty())
            .take(32769)
            .map(str::parse::<f64>)
            .collect::<std::result::Result<Vec<_>, _>>()
            .ok()?;
        let quads = if coords.is_some() {
            let (qs, tail) = v.as_chunks::<8>();
            if !tail.is_empty() {
                return None;
            }
            qs.iter().copied().map(normalize_quad).collect()
        } else {
            let [a, b, c, d] = <[f64; 4]>::try_from(v).ok()?;
            vec![[a, d, c, d, a, b, c, b]]
        };
        let text = n
            .children()
            .find(|child| child.has_tag_name("contents"))
            .map(|child| {
                child
                    .descendants()
                    .filter(|x| x.is_text())
                    .filter_map(|x| x.text())
                    .collect()
            })
            .unwrap_or_default();
        rows.push((
            page,
            NewMark {
                kind,
                quads,
                color,
                text,
                author: n.attribute("title").unwrap_or_default().into(),
                date: n.attribute("date").unwrap_or_default().into(),
            },
        ));
        if rows.len() > MAX_LISTED_MARKS {
            return None;
        }
    }
    Some(rows)
}

// FDF omits the PDF cross-reference table. Read dictionary objects in order,
// resolving only references in the annotation array. Never follow file actions.
fn fdf(mut data: &[u8]) -> Option<Batch> {
    let ctx = ReaderContext::dummy();
    let mut objects = HashMap::new();
    let mut list = None;
    loop {
        let mut r = Reader::new(data);
        r.skip_white_spaces_and_comments();
        data = &data[r.offset()..];
        if data.starts_with(b"trailer") {
            break;
        }
        let mut token = || {
            let end = data.iter().position(u8::is_ascii_whitespace)?;
            let part = &data[..end];
            data = data[end..].trim_ascii_start();
            Some(part)
        };
        let id = std::str::from_utf8(token()?).ok()?.parse::<u32>().ok()?;
        if token()? != b"0" || token()? != b"obj" {
            return None;
        }
        let mut r = Reader::new(data);
        let dict = r.read_with_context::<HDict<'_>>(&ctx)?;
        r.skip_white_spaces_and_comments();
        data = data[r.offset()..].strip_prefix(b"endobj")?;
        if let Some(root) = dict.get::<HDict<'_>>(b"FDF") {
            list = root.get::<HArray<'_>>(b"Annots");
        }
        if objects.insert(id, dict).is_some() || objects.len() > MAX_LISTED_MARKS + 1 {
            return None;
        }
    }
    let mut rows = vec![];
    let mut resolved = BTreeSet::new();
    for entry in list?.raw_iter() {
        let d = match entry {
            MaybeRef::Ref(r) if !resolved.insert(r.obj_number) => continue,
            MaybeRef::Ref(r) => objects.get(&r.obj_number)?,
            MaybeRef::NotRef(HObject::Dict(ref d)) => d,
            _ => return None,
        };
        let Some(kind) = d
            .get::<HName<'_>>(b"Subtype")
            .and_then(|s| MarkKind::from_subtype(s.as_ref()))
            .filter(|k| k.drawn_here())
        else {
            continue;
        };
        if d.get_ref(b"IRT").is_some() {
            continue;
        }
        let page = usize::try_from(d.get::<i32>(b"Page")?).ok()?;
        let string = |key: &[u8]| read_text(d, key, Limits::default());
        rows.push((
            page,
            NewMark {
                kind,
                quads: read_quads(d, kind),
                color: read_color(d).unwrap_or([255, 226, 102]),
                text: string(b"Contents"),
                author: string(b"T"),
                date: string(b"M"),
            },
        ));
        if rows.len() > MAX_LISTED_MARKS {
            return None;
        }
    }
    Some(rows)
}

fn identity(
    page: usize,
    kind: MarkKind,
    quads: &[Quad],
    author: &str,
    text: &str,
) -> (usize, MarkKind, Vec<i64>, String, String) {
    // PDF writers round coordinates. Notes also lose their orientation on save.
    let coords = if kind == MarkKind::Note {
        quads_bounds(quads).to_vec()
    } else {
        quads.iter().flatten().copied().collect()
    };
    (
        page,
        kind,
        coords.iter().map(|v| (v * 100.).round() as i64).collect(),
        author.into(),
        clean_text(text),
    )
}

/// Merge a complete batch as one undoable edit, ignoring annotations already present.
pub fn import(edit: &mut EditSession, data: &[u8]) -> Result<usize> {
    let input_size = data.len();
    let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
    let format = if data.starts_with(b"%FDF-") {
        "fdf"
    } else if data.trim_ascii_start().starts_with(b"{") {
        "annot.json"
    } else {
        "xfdf"
    };
    traced(format, "import", || {
        if input_size > MAX_BYTES {
            return Err(bad());
        }
        let rows = match format {
            "fdf" => fdf(data),
            "annot.json" => web::parse(edit.live_document()?.as_ref(), data),
            _ => xfdf(data),
        }
        .ok_or_else(bad)?;
        merge(edit, rows)
    })
}

fn merge(edit: &mut EditSession, mut rows: Batch) -> Result<usize> {
    if rows.is_empty() {
        return Err(bad());
    }
    let (old, capped) = edit.marks();
    if capped {
        return Err(bad());
    }
    let mut seen: std::collections::HashSet<_> = old
        .iter()
        .map(|m| identity(m.page, m.kind, &m.quads, &m.author, &m.text))
        .collect();
    for (page, m) in &rows {
        if *page >= edit.page_count()
            || m.quads.is_empty()
            || m.quads.len() > 4096
            || m.quads
                .iter()
                .flatten()
                .any(|v| !v.is_finite() || v.abs() > 1e7)
            || m.text.chars().count() > MAX_MARK_TEXT
        {
            return Err(bad());
        }
        let [a, b, c, d] = quads_bounds(&m.quads);
        if a >= c || b >= d {
            return Err(bad());
        }
    }
    rows.retain(|(p, m)| seen.insert(identity(*p, m.kind, &m.quads, &m.author, &m.text)));
    if old.len() + rows.len() > MAX_LISTED_MARKS {
        return Err(bad());
    }
    let count = edit.add_marks(rows)?.len();
    tracing::debug!(count, "imported comments");
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indirect_fdf_annotation_is_read_once() {
        let bytes=b"%FDF-1.2\n1 0 obj\n<< /FDF << /Annots [2 0 R 2 0 R] >> >>\nendobj\n2 0 obj\n<< /Subtype /Text /Page 0 /Rect [0 0 10 10] /Contents (review) >>\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF";
        let rows = fdf(bytes).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1.text, "review");
    }

    #[test]
    fn multiple_lines_and_markup_color() {
        let bytes=br##"<xfdf><annots><highlight page="2" color="#1030FF" coords="0,10,20,10,0,0,20,0,0,30,20,30,0,20,20,20"/></annots></xfdf>"##;
        let rows = xfdf(bytes).unwrap();
        assert_eq!(rows[0].0, 2);
        assert_eq!(rows[0].1.quads.len(), 2);
        assert_eq!(rows[0].1.color, [16, 48, 255]);
    }
}
