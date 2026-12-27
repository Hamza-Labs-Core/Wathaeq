// SPDX-License-Identifier: MPL-2.0
//! Read drawing order from the decoded operators. Spans point into the exact
//! stream we later surround with marked content, never into a re-encoded copy.
use super::{invalid, level};
use crate::{Document, Error, Result};
use hayro_syntax::object::{Dict, Name, Object, String as PdfString};
use std::{collections::BTreeSet, ops::Range};

pub(super) struct Run {
    pub span: Range<usize>,
    pub role: String,
    pub text: String,
    pub mcid: Option<i64>,
    size: i32,
    bold: bool,
}
#[derive(Default)]
pub(super) struct Page {
    pub runs: Vec<Run>,
    pub complex: bool,
}

#[derive(Clone, Default)]
struct Mark {
    mcid: Option<i64>,
    role: String,
    actual: Option<String>,
    artifact: bool,
}

fn read(doc: &Document, index: usize) -> Result<Page> {
    let limits = doc.limits();
    let page = &doc.raw_pdf().pages()[index];
    let mut out = Page::default();
    let Some(data) = page.page_stream() else {
        return Ok(out);
    };
    if data.len() > limits.max_stream_bytes {
        return Err(invalid());
    }
    let mut ops = page.operations();
    let mut state = Mark::default();
    let mut stack = vec![];
    let mut fonts = vec![];
    let (mut size, mut bold, mut simple) = (0, false, false);
    let (mut start, mut count, mut text_bytes) = (0, 0, 0usize);
    while let Some(inst) = ops.next() {
        count += 1;
        if count > limits.max_ops_per_page {
            return Err(invalid());
        }
        let op: &[u8] = inst.operator;
        let pos = (op.as_ptr() as usize)
            .checked_sub(data.as_ptr() as usize)
            .ok_or_else(invalid)?;
        if pos < start || !data.get(pos..).is_some_and(|s| s.starts_with(op)) {
            return Err(invalid());
        }
        let end = pos + op.len();
        let span = start..end;
        start = end;
        let args: Vec<_> = inst.operands().take(4).collect();
        let mut text = String::new();
        let mut picture = false;
        match (op, args.as_slice()) {
            (b"q", _) => {
                if fonts.len() >= limits.max_depth {
                    return Err(invalid());
                }
                fonts.push((size, bold, simple));
            }
            (b"Q", _) => {
                if let Some(f) = fonts.pop() {
                    (size, bold, simple) = f
                }
            }
            (b"Tf", [Object::Name(name), Object::Number(n)]) => {
                size = (n.as_f64().abs() * 10.).round() as i32;
                let resources = page.resources();
                let font = resources.get_font(name);
                let desc = font.as_ref().and_then(|f| f.get::<Dict>(b"FontDescriptor"));
                bold = font
                    .as_ref()
                    .and_then(|f| f.get::<Name>(b"BaseFont"))
                    .is_some_and(|n| n.as_str().to_ascii_lowercase().contains("bold"))
                    || desc.is_some_and(|d| {
                        d.get::<i32>(b"FontWeight").is_some_and(|w| w >= 600)
                            || d.get::<u32>(b"Flags").is_some_and(|f| f & 0x40000 != 0)
                    });
                simple = font.is_some_and(|f| {
                    f.get::<Name>(b"Subtype")
                        .is_some_and(|n| matches!(n.as_ref(), b"Type1" | b"TrueType"))
                });
            }
            (b"BDC" | b"BMC", [Object::Name(name), rest @ ..]) => {
                if stack.len() >= limits.max_marked_content_depth {
                    return Err(invalid());
                }
                stack.push(state.clone());
                state.artifact |= name.as_str() == "Artifact";
                if level(name.as_str()).is_some() {
                    state.role = name.as_str().into()
                }
                if let [Object::Dict(props)] = rest {
                    if let Some(id) = props.get::<u32>(b"MCID") {
                        state.mcid = Some(id.into())
                    }
                    if let Some(alt) = props.get::<PdfString>(b"ActualText") {
                        state.actual = Some(crate::decode_pdf_string_bounded(
                            alt.as_bytes(),
                            limits.max_string_bytes,
                        ))
                    }
                }
            }
            (b"EMC", _) => state = stack.pop().unwrap_or_default(),
            (b"BI" | b"ID" | b"EI", _) => out.complex = true,
            (b"Do", [Object::Name(n)]) if !state.artifact => {
                picture = page.resources().get_x_object(n).is_some_and(|s| {
                    s.dict()
                        .get::<Name>(b"Subtype")
                        .is_some_and(|t| t.as_ref() == b"Image")
                });
                if !picture {
                    out.complex = true
                }
            }
            (b"f" | b"F" | b"f*" | b"S" | b"s" | b"B" | b"B*" | b"b" | b"b*" | b"sh", _)
                if !state.artifact =>
            {
                picture = true
            }
            (b"Tj" | b"TJ" | b"'" | b"\"", _) if !state.artifact => {
                if let Some(actual) = state.actual.take() {
                    text = actual
                } else if simple {
                    let mut append = |s: &[u8]| {
                        if text.len() < limits.max_string_bytes
                            && s.iter().all(|b| matches!(b, 32..=126))
                        {
                            text.push_str(&crate::decode_pdf_string_bounded(
                                s,
                                limits.max_string_bytes - text.len(),
                            ));
                        }
                    };
                    match args.last() {
                        Some(Object::String(s)) => append(s.as_bytes()),
                        Some(Object::Array(a)) => {
                            for s in a.filter_iter::<PdfString>() {
                                append(s.as_bytes())
                            }
                        }
                        _ => {}
                    }
                }
                text_bytes += text.len();
                if text_bytes > limits.max_page_text_bytes {
                    return Err(invalid());
                }
                out.runs.push(Run {
                    span,
                    role: if state.role.is_empty() {
                        "P".into()
                    } else {
                        state.role.clone()
                    },
                    text,
                    mcid: state.mcid,
                    size,
                    bold,
                });
                continue;
            }
            _ => {}
        }
        if picture {
            out.runs.push(Run {
                span,
                role: "Figure".into(),
                text,
                mcid: state.mcid,
                size: 0,
                bold: false,
            })
        }
    }
    // Use the renderer’s Unicode reconstruction for composite fonts. Only pair
    // lines and operators when the correspondence is unambiguous.
    if out
        .runs
        .iter()
        .any(|r| r.role != "Figure" && r.text.is_empty())
    {
        let logical = doc.page_text(index)?;
        let lines: Vec<_> = logical
            .text
            .lines()
            .filter(|s| !s.trim().is_empty())
            .collect();
        if out.runs.iter().filter(|r| r.role != "Figure").count() == lines.len() {
            let runs = out.runs.iter_mut().filter(|r| r.role != "Figure");
            for (run, line) in runs.zip(lines) {
                if run.text.is_empty() {
                    run.text = line.chars().take(1000).collect()
                }
            }
        }
    }
    Ok(out)
}

pub(super) fn scan(doc: &Document) -> Result<Vec<Page>> {
    let mut pages = Vec::new();
    let mut budget = doc.limits().max_objects.min(250_000);
    let mut sizes = Vec::new();
    let mut bytes_left = doc.limits().max_total_decompressed_bytes;
    for i in 0..doc.page_count() {
        let page = read(doc, i)?;
        for run in &page.runs {
            bytes_left = bytes_left.checked_sub(run.text.len()).ok_or_else(invalid)?;
        }
        budget = budget
            .checked_sub(page.runs.len())
            .ok_or_else(|| Error::BudgetExceeded("too many content runs".into()))?;
        sizes.extend(
            page.runs
                .iter()
                .filter(|r| r.size > 0 && !r.bold)
                .map(|r| r.size),
        );
        pages.push(page);
    }
    sizes.sort_unstable();
    // On a short page the title and subtitle can outnumber body lines.
    // The lower quartile also discounts occasional tiny footnotes.
    let body = sizes
        .get(sizes.len().saturating_sub(1) / 4)
        .copied()
        .unwrap_or(120)
        .min(150);
    let styles: BTreeSet<_> = pages
        .iter()
        .flat_map(|p| &p.runs)
        .filter(|r| r.size > 0 && (r.bold || i64::from(r.size) * 10 >= i64::from(body) * 12))
        .map(|r| (r.size, r.bold))
        .collect();
    let styles: Vec<_> = styles.into_iter().rev().take(6).collect();
    for run in pages.iter_mut().flat_map(|p| &mut p.runs) {
        if run.role == "P" && run.text.len() <= 512 {
            if let Some(i) = styles.iter().position(|&s| s == (run.size, run.bold)) {
                run.role = format!("H{}", i + 1)
            }
        }
    }
    Ok(pages)
}
