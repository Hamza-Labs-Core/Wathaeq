// SPDX-License-Identifier: MPL-2.0
//! Web Annotation fragments use one-based page numbers and display points
//! from the top left. Keep the precise PDF quads for multi-line markup, and the points of
//! drawings. A reply has the annotation it answers as its target.
use super::{
    bad, basics, collect, counted, drawing::join, marks_text, traced, Document, EditSession,
    Export, Item, Mark, MarkKind, NewMark, Quad, Rect, Result, ReviewState, StoredDrawing,
    MAX_BYTES, MAX_ITEMS, MAX_POINTS, TYPES, YELLOW,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt::Write;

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

/// Kinds that are drawn along a path. Polygons and polylines are told apart by the path.
const PATHS: [(&str, MarkKind); 7] = [
    ("ink", MarkKind::Ink),
    ("line", MarkKind::Line),
    ("arrow", MarkKind::Arrow),
    ("square", MarkKind::Rectangle),
    ("circle", MarkKind::Oval),
    ("polyline", MarkKind::Other),
    ("polygon", MarkKind::Other),
];

fn word(item: &Item) -> &'static str {
    if item.drawing.as_ref().is_some_and(|d| d.closed) {
        return "polygon";
    }
    TYPES
        .iter()
        .chain(&PATHS)
        .find(|(_, kind)| *kind == item.mark.kind)
        .map_or("stamp", |(word, _)| *word)
}

/// The box of a comment as the page is shown.
fn place(doc: &Document, item: &Item) -> Result<Rect> {
    if item.drawing.is_none() {
        return displayed(doc, item.page, &item.mark.quads);
    }
    let [x, y, r, t] = item.frame();
    displayed(doc, item.page, &[[x, t, r, t, x, y, r, y]])
}

/// The path for readers that draw more than a box.
fn svg(doc: &Document, item: &Item, drawing: &StoredDrawing) -> Result<String> {
    let at = |[x, y]: [f64; 2]| doc.quad_display(item.page, &[x, y, x, y, x, y, x, y]);
    let shape = match item.mark.kind {
        MarkKind::Rectangle | MarkKind::Oval => {
            let (a, b) = (at(drawing.points[0])?, at(drawing.points[1])?);
            let (x, y) = (a.x.min(b.x), a.y.min(b.y));
            let (w, h) = ((a.x - b.x).abs(), (a.y - b.y).abs());
            if item.mark.kind == MarkKind::Rectangle {
                format!(r#"<rect x="{x:.2}" y="{y:.2}" width="{w:.2}" height="{h:.2}"/>"#)
            } else {
                let (rx, ry) = (w / 2., h / 2.);
                let (cx, cy) = (x + rx, y + ry);
                format!(r#"<ellipse cx="{cx:.2}" cy="{cy:.2}" rx="{rx:.2}" ry="{ry:.2}"/>"#)
            }
        }
        _ => {
            let mut path = String::new();
            for stroke in drawing.strokes() {
                for (i, point) in stroke.iter().enumerate() {
                    let p = at(*point)?;
                    let step = if i == 0 { 'M' } else { 'L' };
                    write!(path, "{step}{:.2} {:.2}", p.x, p.y).map_err(|_| bad())?;
                }
            }
            if drawing.closed {
                path.push('Z');
            }
            format!(r#"<path d="{path}"/>"#)
        }
    };
    Ok(format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg">{shape}</svg>"#
    ))
}

/// The identifier of an annotation, from the name it keeps in every file.
pub(super) fn iri(name: &str) -> String {
    if ["urn:", "http://", "https://"]
        .iter()
        .any(|scheme| name.starts_with(scheme))
    {
        return name.to_owned();
    }
    format!("urn:wathaeq:annotation:{:x}", Sha256::digest(name))
}

fn written(doc: &Document, source: &str, item: &Item) -> Result<Value> {
    let mark = &item.mark;
    let mut own = json!({"date": mark.date});
    if !item.name.is_empty() {
        own["name"] = json!(item.name);
    }
    let (motivation, target) = if let Some(to) = &item.answers {
        let motivation = match item.state {
            Some(state) => {
                own["state"] = json!(state.word());
                "assessing"
            }
            None => "replying",
        };
        (motivation, json!(iri(to)))
    } else {
        own["kind"] = json!(word(item));
        own["color"] = json!(mark.color);
        let r = place(doc, item)?;
        let fragment = format!(
            "#page={}&xywh={},{},{},{}",
            item.page + 1,
            r.x,
            r.y,
            r.w,
            r.h
        );
        let mut selector = json!({"type": "FragmentSelector", "value": fragment});
        if let Some(drawing) = &item.drawing {
            own["strokes"] = json!(drawing.strokes());
            own["width"] = json!(drawing.width);
            own["opacity"] = json!(drawing.opacity);
            own["fill"] = json!(drawing.fill);
            let path = svg(doc, item, drawing)?;
            selector = json!([selector, {"type": "SvgSelector", "value": path}]);
        } else {
            own["quads"] = json!(mark.quads);
        }
        let motivation = if marks_text(mark.kind) {
            "highlighting"
        } else {
            "commenting"
        };
        let target = json!({"type": "SpecificResource", "source": source, "selector": selector});
        (motivation, target)
    };
    let mut out = json!({
        "type": "Annotation",
        "motivation": motivation,
        "body": {"type": "TextualBody", "format": "text/plain", "value": mark.text},
        "target": target,
        (PDF): own
    });
    if !mark.author.is_empty() {
        out["creator"] = json!({"type": "Person", "name": mark.author});
    }
    let id = if item.name.is_empty() {
        let seen = serde_json::to_vec(&out).map_err(|_| bad())?;
        format!("urn:wathaeq:annotation:{:x}", Sha256::digest(seen))
    } else {
        iri(&item.name)
    };
    out["id"] = json!(id);
    Ok(out)
}

/// Serialize the listed notes and text markup. Fails when there are none. Everything else is left
/// out without a word: use [`export_web_session`] for replies, decisions, drawings and stamps, and
/// to learn how many comments are not in the file.
pub fn export_web(doc: &Document, rows: &[Mark]) -> Result<Vec<u8>> {
    traced("annot.json", "export", || page(doc, &basics(rows)?))
}

/// Serialize the listed comments of `edit` with replies, decisions, drawings and stamps. Fails for
/// an empty list. What cannot be transferred is counted in [`Export::skipped`].
pub fn export_web_session(edit: &EditSession, rows: &[Mark]) -> Result<Export> {
    counted("annot.json", || {
        let doc = edit.live_document()?;
        // A place outside its page cannot be read back.
        let fits = |item: &Item| {
            let info = doc.page_info(item.page);
            let (Ok(r), Ok(info)) = (place(&doc, item), info) else {
                return false;
            };
            r.w > 0. && r.h > 0. && !r.off_page(info)
        };
        let (items, exported) = collect(edit, rows, fits)?;
        Ok(Export {
            bytes: page(&doc, &items)?,
            exported,
            skipped: rows.len() - exported,
        })
    })
}

/// Do not put the source filename or a local URI in the interchange file.
fn page(doc: &Document, items: &[Item]) -> Result<Vec<u8>> {
    let mut out =
        format!(r#"{{"@context":"{CONTEXT}","type":"AnnotationPage","items":["#).into_bytes();
    let bytes: &[u8] = doc.raw_pdf().data().as_ref();
    let source = format!("urn:wathaeq:document:{:x}", Sha256::digest(bytes));
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        let item = written(doc, &source, item)?;
        serde_json::to_writer(&mut out, &item).map_err(|_| bad())?;
        if out.len() > MAX_BYTES - 128 {
            return Err(bad());
        }
    }
    let id = Sha256::digest(&out);
    out.extend_from_slice(format!(r#"],"id":"urn:wathaeq:annotations:{id:x}"}}"#).as_bytes());
    Ok(out)
}
fn selector(target: &Value) -> Option<(usize, Rect)> {
    let fragment = if let Some(iri) = target.as_str() {
        iri.split_once('#')?.1
    } else {
        let selector = &target["selector"];
        let is_fragment = |s: &&Value| s["type"] == "FragmentSelector";
        let selector = match selector.as_array() {
            Some(several) => several.iter().find(is_fragment)?,
            None => Some(selector).filter(is_fragment)?,
        };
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
/// The path of a drawing. The number of points is known before they are read.
fn path(pdf: &Value, kind: MarkKind, closed: bool) -> Option<StoredDrawing> {
    let strokes = pdf["strokes"].as_array()?;
    let count = |stroke: &Value| stroke.as_array().map_or(0, Vec::len);
    if strokes.iter().map(count).sum::<usize>() > MAX_POINTS {
        return None;
    }
    let strokes: Vec<Vec<[f64; 2]>> = serde_json::from_value(pdf["strokes"].clone()).ok()?;
    let (points, starts) = join(strokes);
    let drawing = StoredDrawing {
        points,
        width: pdf["width"].as_f64()?,
        opacity: pdf["opacity"].as_f64()?,
        fill: serde_json::from_value(pdf["fill"].clone()).ok()?,
        starts,
        closed,
    };
    drawing.usable(kind)
}

/// The name that an annotation has in a PDF: its own, or else its identifier.
fn name(item: &Value) -> &str {
    item[PDF]["name"]
        .as_str()
        .or_else(|| item["id"].as_str())
        .unwrap_or_default()
}

fn row(doc: &Document, item: &Value, names: &HashMap<&str, &str>) -> Option<Item> {
    if item["type"] != "Annotation" {
        return None;
    }
    let body = &item["body"];
    let body = body.as_array().map_or(Some(body), |v| {
        v.iter().find(|b| b["type"] == "TextualBody")
    })?;
    let motivation = item["motivation"].as_str()?;
    let text = if body.is_null() && motivation == "highlighting" {
        String::new()
    } else if body["type"] == "TextualBody" {
        body["value"].as_str()?.to_owned()
    } else {
        return None;
    };
    let mut mark = NewMark {
        kind: MarkKind::Note,
        quads: Vec::new(),
        color: YELLOW,
        text,
        author: item["creator"]["name"].as_str().unwrap_or_default().into(),
        date: item[PDF]["date"].as_str().unwrap_or_default().into(),
    };
    let own_name = name(item).to_owned();
    // Files without the names were written before there were any. Their identifiers only say
    // what is in them.
    let named = item.get(PDF).is_none_or(|own| own["name"].is_string());
    if matches!(motivation, "replying" | "assessing") {
        let target = &item["target"];
        let to = target
            .as_str()
            .or_else(|| target["id"].as_str())
            .or_else(|| target["source"].as_str())?;
        let decision = motivation == "assessing";
        let state = item[PDF]["state"].as_str().filter(|_| decision);
        return Some(Item {
            name: own_name,
            named,
            page: 0,
            answers: Some(names.get(to).copied().unwrap_or(to).to_owned()),
            decision,
            state: state.and_then(ReviewState::parse_word),
            mark,
            drawing: None,
        });
    }
    let (page, r) = selector(&item["target"])?;
    if r.off_page(doc.page_info(page).ok()?) {
        return None;
    }
    mark.kind = match motivation {
        "commenting" => MarkKind::Note,
        "highlighting" => MarkKind::Highlight,
        _ => return None,
    };
    let mut drawing = None;
    mark.quads = vec![doc.display_quad(page, r).ok()?];
    if let Some(pdf) = item.get(PDF) {
        let tag = pdf["kind"].as_str()?;
        let known = TYPES.iter().chain(&PATHS).find(|(name, _)| *name == tag);
        let original = match known {
            Some((_, kind)) => *kind,
            None if tag == "stamp" => MarkKind::Stamp,
            None => return None,
        };
        if marks_text(original) != marks_text(mark.kind) {
            return None;
        }
        mark.kind = original;
        mark.color = serde_json::from_value(pdf["color"].clone()).ok()?;
        if PATHS.iter().any(|(name, _)| *name == tag) {
            drawing = Some(path(pdf, original, tag == "polygon")?);
            mark.quads.clear();
        } else {
            if pdf["quads"].as_array()?.len() > 4096 {
                return None;
            }
            let exact: Vec<Quad> = serde_json::from_value(pdf["quads"].clone()).ok()?;
            let check = displayed(doc, page, &exact).ok()?;
            if [check.x - r.x, check.y - r.y, check.w - r.w, check.h - r.h]
                .iter()
                .all(|n| n.abs() < 0.01)
            {
                mark.quads = exact;
            }
        }
    }
    Some(Item {
        name: own_name,
        named,
        page,
        answers: None,
        decision: false,
        state: None,
        mark,
        drawing,
    })
}

pub(super) fn parse(doc: &Document, data: &[u8]) -> Option<Vec<Item>> {
    // Interpret this small vocabulary directly. No JSON-LD resolver, context
    // download, target dereference or HTML interpretation is needed.
    let value: Value = serde_json::from_slice(data).ok()?;
    let items = match value["type"].as_str()? {
        "AnnotationPage" => value["items"].as_array()?.as_slice(),
        "Annotation" => std::slice::from_ref(&value),
        _ => return None,
    };
    if items.len() > MAX_ITEMS {
        return None;
    }
    let names: HashMap<&str, &str> = items
        .iter()
        .filter_map(|item| Some((item["id"].as_str()?, name(item))))
        .collect();
    items.iter().map(|item| row(doc, item, &names)).collect()
}
