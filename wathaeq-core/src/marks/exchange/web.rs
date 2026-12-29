// SPDX-License-Identifier: MPL-2.0
//! Web Annotation fragments use one-based page numbers and display points
//! from the top left. Keep the precise PDF quads for multi-line markup.
use super::{
    bad, traced, Batch, Document, Mark, MarkKind, NewMark, Quad, Rect, Result, MAX_BYTES,
    MAX_LISTED_MARKS, TYPES,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const CONTEXT: &str = "http://www.w3.org/ns/anno.jsonld";
const PDF: &str = "urn:wathaeq:pdfMarkup";

fn displayed(doc: &Document, page: usize, quads: &[Quad]) -> Result<Rect> {
    let mut rects = quads.iter().map(|q| doc.quad_display(page, q));
    let mut r = rects.next().ok_or_else(bad)??;
    for rect in rects {
        let other = rect?;
        let x = r.x.min(other.x);
        let y = r.y.min(other.y);
        r = Rect {
            x,
            y,
            w: (r.x + r.w).max(other.x + other.w) - x,
            h: (r.y + r.h).max(other.y + other.h) - y,
        };
    }
    Ok(r)
}

/// Serialize the visible, supported top-level comments. Do not put the
/// source filename or a local URI in the interchange file.
pub fn export_web(doc: &Document, rows: &[Mark]) -> Result<Vec<u8>> {
    traced("annot.json", "export", || {
        let mut out =
            format!(r#"{{"@context":"{CONTEXT}","type":"AnnotationPage","items":["#).into_bytes();
        let bytes: &[u8] = doc.raw_pdf().data().as_ref();
        let source = format!("urn:wathaeq:document:{:x}", Sha256::digest(bytes));
        let mut count = 0;
        for m in rows.iter().filter(|m| m.answers.is_none()) {
            let Some((kind, _)) = TYPES.iter().find(|(_, k)| *k == m.kind) else {
                continue;
            };
            if count >= MAX_LISTED_MARKS || m.quads.len() > 4096 {
                return Err(bad());
            }
            let r = displayed(doc, m.page, &m.quads)?;
            let fragment = format!("#page={}&xywh={},{},{},{}", m.page + 1, r.x, r.y, r.w, r.h);
            let motivation = if m.kind == MarkKind::Note {
                "commenting"
            } else {
                "highlighting"
            };
            let mut item = json!({
                "type": "Annotation",
                "motivation": motivation,
                "body": {"type": "TextualBody", "format": "text/plain", "value": m.text},
                "target": {
                    "type": "SpecificResource",
                    "source": source,
                    "selector": {"type": "FragmentSelector", "value": fragment}
                },
                (PDF): {
                    "kind": kind,
                    "color": m.color.unwrap_or([255,226,102]),
                    "date": m.date,
                    "quads": m.quads
                }
            });
            if !m.author.is_empty() {
                item["creator"] = json!({"type":"Person","name":m.author});
            }
            let id = Sha256::digest(serde_json::to_vec(&item).map_err(|_| bad())?);
            item["id"] = Value::String(format!("urn:wathaeq:annotation:{id:x}"));
            if count > 0 {
                out.push(b',')
            }
            serde_json::to_writer(&mut out, &item).map_err(|_| bad())?;
            if out.len() > MAX_BYTES - 128 {
                return Err(bad());
            }
            count += 1;
        }
        if count == 0 {
            return Err(bad());
        }
        let id = Sha256::digest(&out);
        out.extend_from_slice(format!(r#"],"id":"urn:wathaeq:annotations:{id:x}"}}"#).as_bytes());
        Ok(out)
    })
}
fn selector(target: &Value) -> Option<(usize, Rect)> {
    let fragment = if let Some(iri) = target.as_str() {
        iri.split_once('#')?.1
    } else {
        let selector = &target["selector"];
        if selector["type"] != "FragmentSelector" {
            return None;
        }
        selector["value"].as_str()?.trim_start_matches('#')
    };
    let (page, xywh) = fragment.strip_prefix("page=")?.split_once("&xywh=")?;
    let page = page.parse::<usize>().ok()?.checked_sub(1)?;
    let mut values = xywh.strip_prefix("pixel:").unwrap_or(xywh).split(',');
    let mut next = || {
        values
            .next()?
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite() && v.abs() <= 1e7)
    };
    let (x, y, w, h) = (next()?, next()?, next()?, next()?);
    if values.next().is_some() || w <= 0. || h <= 0. {
        return None;
    }
    Some((page, Rect { x, y, w, h }))
}
fn row(doc: &Document, item: &Value) -> Option<(usize, NewMark)> {
    if item["type"] != "Annotation" {
        return None;
    }
    let (page, r) = selector(&item["target"])?;
    if r.off_page(doc.page_info(page).ok()?) {
        return None;
    }
    let body = &item["body"];
    let body = body.as_array().map_or(Some(body), |v| {
        v.iter().find(|b| b["type"] == "TextualBody")
    })?;
    let mut kind = match item["motivation"].as_str()? {
        "commenting" => MarkKind::Note,
        "highlighting" => MarkKind::Highlight,
        _ => return None,
    };
    let text = if body.is_null() && kind == MarkKind::Highlight {
        String::new()
    } else if body["type"] == "TextualBody" {
        body["value"].as_str()?.to_owned()
    } else {
        return None;
    };
    let mut color = [255, 226, 102];
    let mut date = String::new();
    let mut quads = vec![doc.display_quad(page, r).ok()?];
    if let Some(pdf) = item.get(PDF) {
        let tag = pdf["kind"].as_str()?;
        let &(_, original) = TYPES.iter().find(|(name, _)| *name == tag)?;
        if (original == MarkKind::Note) != (kind == MarkKind::Note) {
            return None;
        }
        kind = original;
        color = serde_json::from_value(pdf["color"].clone()).ok()?;
        date = pdf["date"].as_str()?.into();
        if pdf["quads"].as_array()?.len() > 4096 {
            return None;
        }
        let exact: Vec<Quad> = serde_json::from_value(pdf["quads"].clone()).ok()?;
        let check = displayed(doc, page, &exact).ok()?;
        if [check.x - r.x, check.y - r.y, check.w - r.w, check.h - r.h]
            .iter()
            .all(|n| n.abs() < 0.01)
        {
            quads = exact
        }
    }
    let author = item["creator"]["name"].as_str().unwrap_or_default().into();
    Some((
        page,
        NewMark {
            kind,
            text,
            author,
            quads,
            color,
            date,
        },
    ))
}

pub(super) fn parse(doc: &Document, data: &[u8]) -> Option<Batch> {
    // Interpret this small vocabulary directly. No JSON-LD resolver, context
    // download, target dereference or HTML interpretation is needed.
    let value: Value = serde_json::from_slice(data).ok()?;
    let items = match value["type"].as_str()? {
        "AnnotationPage" => value["items"].as_array()?.as_slice(),
        "Annotation" => std::slice::from_ref(&value),
        _ => return None,
    };
    if items.len() > MAX_LISTED_MARKS {
        return None;
    }
    items.iter().map(|item| row(doc, item)).collect()
}
