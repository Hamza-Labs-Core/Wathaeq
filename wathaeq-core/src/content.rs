// SPDX-License-Identifier: MPL-2.0
//! Edit individual drawing instructions in the visual source of a page.
use crate::{
    image_io::decode_image,
    overlay,
    pages::{extract_with, PageOrigin},
    writer::{PdfBuilder, PdfVal},
    Document, EditSession, Error, Result,
};
use hayro_syntax::object::{Name, Object};
use std::{ops::Range, sync::Arc};

/// One editable occurrence, in stream order.
#[derive(Debug, PartialEq)]
pub enum Item {
    /// A simple text run.
    Text(String),
    /// A painted image, possibly shared with other occurrences.
    Picture,
}
/// A change to one occurrence.
pub enum Change<'a> {
    /// Replace a run.
    Text(&'a str),
    /// Encoded picture bytes.
    Picture(&'a [u8]),
    /// Translate in units of the picture's width and height.
    Move(f64, f64),
    /// Omit this drawing.
    Remove,
}

fn invalid() -> Error {
    Error::InvalidPdf("unsupported page content edit".into())
}

struct Target {
    item: Item,
    span: Range<usize>,
    font: Option<(Range<usize>, f64, bool)>,
}

fn scan(doc: &Document, index: usize) -> Result<Vec<Target>> {
    let page = doc.raw_pdf().pages().get(index).ok_or_else(invalid)?;
    let Some(data) = page.page_stream() else {
        return Ok(vec![]);
    };
    if data.len() > doc.limits().max_stream_bytes {
        return Err(invalid());
    }
    let mut ops = page.operations();
    let mut targets = vec![];
    let mut start = 0;
    let mut font = None;
    let mut pending: Option<Target> = None;
    let mut count = 0;
    let mut marked = 0usize;
    let mut actual: Option<Target> = None;
    let mut marked_show = false;
    let mut positioned = false;
    let mut visible = true;
    let mut visibility = Vec::new();
    while let Some(inst) = ops.next() {
        count += 1;
        if count > doc.limits().max_ops_per_page {
            return Err(invalid());
        }
        // Hayro borrows unescaped operators directly from the decoded page. Reject
        // synthetic or escaped operators, whose addresses cannot delimit operands.
        let op: &[u8] = inst.operator;
        let at = (op.as_ptr() as usize)
            .checked_sub(data.as_ptr() as usize)
            .ok_or_else(invalid)?;
        if at < start || at > data.len() || !data[at..].starts_with(op) {
            return Err(invalid());
        }
        let end = at + op.len();
        let span = start..end;
        start = end;
        // A changed advance must never shift the next drawing. Only offer a run
        // when the next instruction discards or resets its text matrix.
        if matches!(op, b"ET" | b"Tm" | b"Td" | b"TD" | b"T*") && (!marked_show || op == b"ET") {
            if let Some(t) = pending.take() {
                targets.push(t)
            }
        }
        pending = None;
        if marked == 0 {
            marked_show = false;
        }
        let args: Vec<_> = inst.operands().collect();
        if marked > 0 && !matches!(op, b"EMC" | b"Tj" | b"TJ" | b"Tf" | b"Td") {
            actual = None;
        }
        match (op, args.as_slice()) {
            (b"BI" | b"ID" | b"EI", _) => return Err(invalid()),
            (b"BDC", [Object::Name(_), Object::Dict(dict)])
                if marked == 0 && positioned && visible =>
            {
                marked = 1;
                if let (Some((restore, size, _)), Some(s)) = (
                    font.clone(),
                    dict.get::<hayro_syntax::object::String>(b"ActualText"),
                ) {
                    let text = crate::security::decode_pdf_string_bounded(s.as_bytes(), 4097);
                    if !text.is_empty() && text.len() <= 4096 {
                        actual = Some(Target {
                            item: Item::Text(text),
                            span,
                            font: Some((restore, size, false)),
                        });
                    }
                }
            }
            (b"BDC" | b"BMC", _) => marked += 1,
            (b"EMC", _) => {
                marked = marked.saturating_sub(1);
                if let Some(mut run) = actual.take().filter(|_| marked_show) {
                    run.span.end = end;
                    pending = Some(run);
                }
            }
            (b"BT", _) => {
                font = None;
                positioned = true;
            }
            (b"Tm" | b"Td" | b"TD" | b"T*", _) => positioned = true,
            (b"Tr", [Object::Number(n)]) => visible = (0..=2).contains(&n.as_i64()),
            (b"q", _) => {
                if visibility.len() >= doc.limits().max_depth {
                    return Err(invalid());
                }
                visibility.push(visible);
                font = None;
            }
            (b"Q", _) => {
                visible = visibility.pop().ok_or_else(invalid)?;
                font = None;
            }
            (b"ET" | b"gs", _) => font = None,
            (b"Tf", [Object::Name(name), Object::Number(size)]) => {
                font = None;
                if let Some(f) = page.resources().get_font(name) {
                    let kind = f.get::<Name>(b"Subtype");
                    let simple = kind.is_some_and(|k| matches!(k.as_ref(), b"Type1" | b"TrueType"));
                    let size = size.as_f64();
                    let encoding = !f.contains_key(b"Encoding")
                        || f.get::<Name>(b"Encoding").is_some_and(|n| {
                            matches!(
                                n.as_ref(),
                                b"WinAnsiEncoding" | b"StandardEncoding" | b"MacRomanEncoding"
                            )
                        });
                    if simple && (0.01..=4096.).contains(&size) && encoding {
                        let standard = !f.contains_key(b"FontDescriptor")
                            && f.get::<Name>(b"BaseFont").is_some_and(|n| {
                                matches!(n.as_ref(), b"Helvetica" | b"Times-Roman" | b"Courier")
                            });
                        font = Some((span, size, standard));
                    }
                }
            }
            (b"Tj" | b"TJ", [arg]) => {
                if marked > 0 {
                    marked_show = true;
                }
                if positioned && visible && marked == 0 && font.is_some() {
                    let bytes = match arg {
                        Object::String(s) => s.as_bytes().to_vec(),
                        Object::Array(a) => a
                            .filter_iter::<hayro_syntax::object::String>()
                            .flat_map(|s| s.as_bytes().to_vec())
                            .collect(),
                        _ => vec![],
                    };
                    if !bytes.is_empty()
                        && bytes.len() <= 4096
                        && bytes.iter().all(|b| matches!(b, 32..=126))
                    {
                        pending = Some(Target {
                            item: Item::Text(String::from_utf8(bytes).map_err(|_| invalid())?),
                            span,
                            font: font.clone(),
                        });
                    }
                }
                positioned = false;
            }
            (b"'" | b"\"", _) => positioned = false,
            (b"Do", [Object::Name(name)])
                if page.resources().get_x_object(name).is_some_and(|s| {
                    s.dict()
                        .get::<Name>(b"Subtype")
                        .is_some_and(|n| n.as_ref() == b"Image")
                }) =>
            {
                targets.push(Target {
                    item: Item::Picture,
                    span,
                    font: None,
                });
            }
            _ => {}
        }
    }
    Ok(targets)
}

fn resource(b: &mut PdfBuilder, page: u32, key: &[u8], depth: usize) -> Result<String> {
    overlay::ensure_page_resources_dict(b, page, None, depth)?;
    overlay::ensure_resource_subdict(b, page, key, None, depth)?;
    let dict = b
        .get_object(page)
        .and_then(|p| p.dict_get(b"Resources"))
        .and_then(|r| r.dict_get(key))
        .ok_or_else(invalid)?;
    for i in 0..=dict.dict_entries().ok_or_else(invalid)?.len() {
        let name = format!("WEdit{i}");
        if dict.dict_get(name.as_bytes()).is_none() {
            return Ok(name);
        }
    }
    Err(invalid())
}

fn register(b: &mut PdfBuilder, page: u32, key: &[u8], name: &str, id: u32) -> Result<()> {
    let p = b.get_object_mut(page).ok_or_else(invalid)?;
    let mut resources = p.dict_get(b"Resources").cloned().ok_or_else(invalid)?;
    let mut group = resources.dict_get(key).cloned().ok_or_else(invalid)?;
    group.dict_set(name.as_bytes(), PdfVal::obj_ref(id));
    resources.dict_set(key, group);
    p.dict_set(b"Resources", resources);
    Ok(())
}

impl EditSession {
    fn visual(&self, page: usize) -> Result<(usize, usize)> {
        match self.current.pages.get(page).ok_or_else(invalid)?.origin {
            PageOrigin::SourcePage {
                source_idx,
                page_idx,
            } => Ok((source_idx, page_idx)),
            PageOrigin::Replaced {
                visual_source_idx,
                visual_page_idx,
                ..
            } => Ok((visual_source_idx, visual_page_idx)),
            _ => Err(invalid()),
        }
    }
    /// List independently editable runs and picture occurrences.
    pub fn page_items(&self, page: usize) -> Result<Vec<Item>> {
        let (src, index) = self.visual(page)?;
        Ok(scan(&self.sources[src], index)?
            .into_iter()
            .map(|t| t.item)
            .collect())
    }

    /// Replace the visual source in one undo step. Returns whether a substitute font was used.
    #[tracing::instrument(level = "debug", skip(self, change))]
    pub fn change_item(&mut self, page: usize, item: usize, change: Change<'_>) -> Result<bool> {
        self.ensure_base_editable("edit page content")?;
        let (src, index) = self.visual(page)?;
        if self.is_restricted(0) || self.is_restricted(src) {
            return Err(Error::EncryptionUnsupported("restricted page".into()));
        }
        let doc = &self.sources[src];
        let target = scan(doc, index)?
            .into_iter()
            .nth(item)
            .ok_or_else(invalid)?;
        let data = doc.raw_pdf().pages()[index]
            .page_stream()
            .ok_or_else(invalid)?;
        let mut fallback = false;
        let written = extract_with(doc, &[index], |b, p| {
            let mut out = data[..target.span.start].to_vec();
            out.push(b'\n');
            match (&target.item, change) {
                (_, Change::Remove) => {}
                (Item::Picture, Change::Move(x, y)) if x.abs() <= 100. && y.abs() <= 100. => {
                    out.extend_from_slice(format!("q 1 0 0 1 {x:.6} {y:.6} cm\n").as_bytes());
                    out.extend_from_slice(&data[target.span.clone()]);
                    out.extend_from_slice(b"\nQ");
                }
                (Item::Picture, Change::Picture(bytes)) => {
                    let image = decode_image(bytes, self.limits)?;
                    let id = b.embed_image_with_limits(&image, self.limits)?;
                    let name = resource(b, p, b"XObject", self.limits.max_depth)?;
                    register(b, p, b"XObject", &name, id)?;
                    out.extend_from_slice(format!("/{name} Do").as_bytes());
                }
                (Item::Text(old), Change::Text(text))
                    if !text.is_empty()
                        && text.len() <= 4096
                        && !text.chars().any(char::is_control) =>
                {
                    let (restore, size, standard) = target.font.ok_or_else(invalid)?;
                    if text
                        .bytes()
                        .all(|c| c.is_ascii() && (standard || old.as_bytes().contains(&c)))
                    {
                        out.push(b'<');
                        for byte in text.bytes() {
                            out.extend_from_slice(format!("{byte:02X}").as_bytes())
                        }
                        out.extend_from_slice(b"> Tj");
                    } else {
                        fallback = true;
                        let ops = overlay::replacement_run(b, text, size, |b, id| {
                            let name = resource(b, p, b"Font", self.limits.max_depth)?;
                            register(b, p, b"Font", &name, id)?;
                            Ok(name)
                        })?;
                        out.extend_from_slice(ops.as_bytes());
                        out.extend_from_slice(&data[restore]);
                        out.extend_from_slice(b"\nEMC");
                    }
                }
                _ => return Err(invalid()),
            }
            out.push(b'\n');
            out.extend_from_slice(&data[target.span.end..]);
            let id = b.try_add_object(PdfVal::Stream {
                dict: vec![],
                data: out,
            })?;
            b.get_object_mut(p)
                .ok_or_else(invalid)?
                .dict_set(b"Contents", PdfVal::obj_ref(id));
            Ok(())
        })?;
        if written.unclear {
            return Err(invalid());
        }
        let replacement = Document::open(written.bytes, self.limits)?;
        let slot = self.current.pages[page].clone();
        self.replace_pages(&[page], Arc::new(replacement), &[0])?;
        self.current.pages[page].rotation_delta = slot.rotation_delta;
        self.current.pages[page].crop_override = slot.crop_override;
        tracing::debug!(fallback, "changed page content");
        Ok(fallback)
    }
}
