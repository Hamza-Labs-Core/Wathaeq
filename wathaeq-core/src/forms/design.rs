// SPDX-License-Identifier: MPL-2.0
//! Script-free, single-widget AcroForm fields.
use super::*;
use crate::marks::{apply_to_source, Marks};
use crate::writer::PdfVal as V;

/// Operation on a named field of the current page.
#[derive(Clone, Debug, PartialEq)]
pub enum FieldTool {
    /// Single line of text.
    Text,
    /// Independent check box.
    Tick,
    /// Non-editable drop-down list.
    Choice(Vec<String>),
    /// ISO calendar date, plain text in other readers.
    Date,
    /// Empty digital signature slot.
    Signature,
    /// Reposition an existing widget without changing its value.
    Move,
    /// Delete a single-widget field.
    Remove,
}

pub(crate) struct Design<'a> {
    removed: Cell<Option<usize>>,
    page: usize,
    name: &'a str,
    tool: FieldTool,
    rect: Rect,
    rtl: bool,
}

fn invalid() -> Error {
    Error::InvalidPdf("check the field name, choices, page and position".into())
}

impl EditSession {
    pub(crate) fn form_source(&self, source: usize) -> Result<Arc<Document>> {
        let original = self.sources.get(source).ok_or_else(invalid)?;
        let Some(tail) = self.current.marks.entries.designs.get(&source) else {
            return Ok(original.clone());
        };
        let mut bytes = original.raw_pdf().data().as_ref().to_vec();
        bytes.extend_from_slice(tail);
        Ok(Arc::new(Document::open(bytes, self.limits)?))
    }

    /// Whether cached page images may have obsolete widget geometry or signature slots.
    pub fn has_form_layout_changes(&self) -> bool {
        !self.current.marks.entries.designs.is_empty()
    }

    /// Place or edit a field in displayed page points. Names are unique across the source.
    pub fn design_field(
        &mut self,
        index: usize,
        name: &str,
        tool: FieldTool,
        rect: Rect,
        rtl: bool,
    ) -> Result<()> {
        let name = name.trim();
        if name.is_empty()
            || name.len() > 256
            || name.contains('.')
            || name.chars().any(char::is_control)
            || self.comment_notice() != EditNotice::Free
        {
            return Err(invalid());
        }
        if let FieldTool::Choice(options) = &tool {
            if options.is_empty()
                || options.len() > MAX_OPTIONS
                || options
                    .iter()
                    .any(|s| s.trim().is_empty() || s.len() > 1024)
                || options
                    .iter()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    != options.len()
            {
                return Err(invalid());
            }
        }
        let (source, page) = self.mark_target(index)?.ok_or_else(invalid)?;
        self.ensure_markable(source)?;
        let doc = self.form_source(source)?;
        if acro_form(&doc).is_some_and(|a| a.contains_key(b"XFA")) {
            return Err(invalid());
        }
        let info = doc.page_info(page)?;
        if tool != FieldTool::Remove
            && !(rect.x >= 0.
                && rect.y >= 0.
                && rect.w >= 6.
                && rect.h >= 6.
                && rect.x + rect.w <= info.width
                && rect.y + rect.h <= info.height)
        {
            return Err(invalid());
        }
        // Resolve pending values before changing the widget indices used by the filler.
        let mut values = Marks::default();
        values.entries.clone_from(&self.current.marks.entries);
        values.entries.designs.clear();
        let data = doc.raw_pdf().data();
        let design = Design {
            removed: Cell::new(None),
            page,
            name,
            tool,
            rect,
            rtl,
        };
        let bytes = apply_to_source(&doc, data.as_ref(), source, &values, Some(&design))?;
        let base = self.sources[source].raw_pdf().data();
        let tail: Arc<[u8]> = bytes.get(base.as_ref().len()..).ok_or_else(invalid)?.into();
        let checked = Document::open(bytes, self.limits)?;
        if checked.page_count() != doc.page_count() || !crate::marks::appendable(&checked) {
            return Err(invalid());
        }
        self.push_undo_checkpoint();
        let marks = Arc::make_mut(&mut self.current.marks);
        if let Some(pos) = design.removed.get() {
            marks.widget_removed(source, page, pos);
        }
        let entries = &mut marks.entries;
        entries.values.retain(|(s, _), _| *s != source);
        entries.designs.insert(source, tail);
        tracing::debug!(page = index, rtl, "updated PDF form layout");
        Ok(())
    }
}

fn dictionary(parent: &HDict<'_>, key: &[u8], depth: usize) -> Result<V> {
    match parent.get::<HDict<'_>>(key) {
        Some(d) => convert_dict_preserving_refs(&d, depth, &[]),
        None if !parent.contains_key(key) => Ok(V::Dict(vec![])),
        None => Err(invalid()),
    }
}
fn array(parent: &HDict<'_>, key: &[u8], depth: usize) -> Result<Vec<V>> {
    let Some(a) = parent.get::<HArray<'_>>(key) else {
        return if parent.contains_key(key) {
            Err(invalid())
        } else {
            Ok(vec![])
        };
    };
    a.raw_iter()
        .map(|v| convert_maybe_ref_preserving(v, 0, depth))
        .collect()
}

impl Design<'_> {
    pub(crate) fn write(
        &self,
        doc: &Document,
        builder: &mut PdfBuilder,
        updates: &mut BTreeMap<u32, V>,
        gens: &mut HashMap<u32, u16>,
    ) -> Result<()> {
        let pdf = doc.raw_pdf();
        let xref = pdf.xref();
        let root = obj_id(xref.root_id()).ok_or_else(invalid)?;
        let catalog = xref.get::<HDict<'_>>(xref.root_id()).ok_or_else(invalid)?;
        let raw = pdf.pages()[self.page].raw();
        let pid = raw.obj_id().and_then(obj_id).ok_or_else(invalid)?;
        let depth = doc.limits().max_depth;
        let mut page = convert_dict_preserving_refs(raw, depth, &[b"Annots"])?;
        let mut annots = array(raw, b"Annots", depth)?;
        let mut cat = convert_dict_preserving_refs(&catalog, depth, &[b"AcroForm"])?;
        let mut form = dictionary(&catalog, b"AcroForm", depth)?;
        let acro = acro_form(doc);
        let mut fields = acro
            .as_ref()
            .map(|a| array(a, b"Fields", depth))
            .transpose()?
            .unwrap_or_default();
        if fields.len() > MAX_WIDGETS || annots.len() > doc.limits().max_page_annotations {
            return Err(invalid());
        }
        let reader = Reader::new(doc.limits());
        let mut found = None;
        for (i, item) in fields.iter().enumerate() {
            let V::Ref(n, g) = item else {
                return Err(invalid());
            };
            let d = xref
                .get::<HDict<'_>>(ObjectIdentifier::new(*n, i32::from(*g)))
                .ok_or_else(invalid)?;
            if reader.text(&d, b"T").as_deref() == Some(self.name) {
                if found.is_some()
                    || d.contains_key(b"Kids")
                    || d.contains_key(b"Parent")
                    || d.get::<HName<'_>>(b"Subtype")
                        .is_none_or(|s| s.as_ref() != b"Widget")
                {
                    return Err(invalid());
                }
                let pos = annots
                    .iter()
                    .position(|v| matches!(v,V::Ref(a,b) if a==n && b==g))
                    .ok_or_else(invalid)?;
                found = Some((i, pos, *n, *g, d));
            }
        }
        if reader.spent() {
            return Err(invalid());
        }
        let editing = matches!(self.tool, FieldTool::Move | FieldTool::Remove);
        if editing != found.is_some() {
            return Err(invalid());
        }
        let mut placed = None;
        if self.tool == FieldTool::Remove {
            let (i, pos, _, _, _) = found.ok_or_else(invalid)?;
            fields.remove(i);
            annots.remove(pos);
            self.removed.set(Some(pos));
        } else {
            let [x, y, _, _, _, _, u, v] = doc.display_quad(self.page, self.rect)?;
            let rect = V::rect(x.min(u), y.min(v), x.max(u), y.max(v));
            if let Some((_, pos, n, g, d)) = found {
                placed = Some(pos);
                let mut widget = match updates.remove(&n) {
                    Some(v) => v,
                    None => convert_dict_preserving_refs(&d, depth, &[])?,
                };
                widget.dict_set(b"Rect", rect);
                gens.insert(n, g);
                updates.insert(n, widget);
            } else {
                if fields.len() >= MAX_WIDGETS || annots.len() >= doc.limits().max_page_annotations
                {
                    return Err(invalid());
                }
                let widget = self.widget(builder, pid, rect, (x - u).abs(), (y - v).abs())?;
                let id = builder.try_add_object(widget)?;
                fields.push(V::obj_ref(id));
                placed = Some(annots.len());
                annots.push(V::obj_ref(id));
                if self.tool == FieldTool::Signature {
                    let flags = form.dict_get(b"SigFlags").and_then(V::as_i64).unwrap_or(0);
                    form.dict_set(b"SigFlags", V::Int(flags | 1));
                }
                let mut dr = acro
                    .as_ref()
                    .map(|a| dictionary(a, b"DR", depth))
                    .transpose()?
                    .unwrap_or(V::Dict(vec![]));
                let mut fonts = acro
                    .as_ref()
                    .and_then(|a| a.get::<HDict<'_>>(b"DR"))
                    .map(|d| dictionary(&d, b"Font", depth))
                    .transpose()?
                    .unwrap_or(V::Dict(vec![]));
                if fonts.dict_get(b"WathHelv").is_none() {
                    let font = builder.try_add_object(V::Dict(vec![
                        (b"Type".to_vec(), V::name(b"Font")),
                        (b"Subtype".to_vec(), V::name(b"Type1")),
                        (b"BaseFont".to_vec(), V::name(b"Helvetica")),
                        (b"Encoding".to_vec(), V::name(b"WinAnsiEncoding")),
                    ]))?;
                    fonts.dict_set(b"WathHelv", V::obj_ref(font));
                }
                dr.dict_set(b"Font", fonts);
                form.dict_set(b"DR", dr);
                if form.dict_get(b"DA").is_none() {
                    form.dict_set(b"DA", V::text_str(DA))
                }
            }
        }
        // Some browser viewers walk Annots directly. Sort widget slots only so that
        // unrelated annotations and pending comment changes keep their indices.
        let mut boxes = Vec::new();
        for (i, item) in annots.iter().enumerate() {
            if Some(i) == placed {
                boxes.push(((i, 0), self.rect));
                continue;
            }
            let V::Ref(n, g) = item else { continue };
            let Some(d) = xref.get::<HDict<'_>>(ObjectIdentifier::new(*n, i32::from(*g))) else {
                continue;
            };
            if d.get::<HName<'_>>(b"Subtype")
                .is_none_or(|s| s.as_ref() != b"Widget")
            {
                continue;
            }
            let Some(r) = d.get::<hayro_syntax::object::Rect>(b"Rect") else {
                continue;
            };
            let q = [r.x0, r.y1, r.x1, r.y1, r.x0, r.y0, r.x1, r.y0];
            if let Ok(rect) = doc.quad_display(self.page, &q) {
                boxes.push(((i, 0), rect))
            }
        }
        let slots: Vec<_> = boxes.iter().map(|((i, _), _)| *i).collect();
        by_rows(&mut boxes, self.rtl);
        let ordered: Vec<_> = boxes.iter().map(|((i, _), _)| annots[*i].clone()).collect();
        for (i, item) in slots.into_iter().zip(ordered) {
            annots[i] = item;
        }
        page.dict_set(b"Annots", V::Array(annots));
        page.dict_set(b"Tabs", V::name(b"R"));
        form.dict_set(b"Fields", V::Array(fields));
        let mut prefs = dictionary(&catalog, b"ViewerPreferences", depth)?;
        prefs.dict_set(
            b"Direction",
            V::name(if self.rtl { b"R2L" } else { b"L2R" }),
        );
        cat.dict_set(b"ViewerPreferences", prefs);
        cat.dict_set(b"AcroForm", form);
        for ((n, g), value) in [(root, cat), (pid, page)] {
            gens.insert(n, g);
            updates.insert(n, value);
        }
        Ok(())
    }
    fn widget(&self, builder: &mut PdfBuilder, pid: ObjId, rect: V, w: f64, h: f64) -> Result<V> {
        let mut d = V::Dict(vec![]);
        let ft: &[u8] = match &self.tool {
            FieldTool::Tick => b"Btn",
            FieldTool::Signature => b"Sig",
            FieldTool::Choice(items) => {
                d.dict_set(b"Ff", V::Int(COMBO));
                d.dict_set(
                    b"Opt",
                    V::Array(items.iter().map(|s| V::text_str(s)).collect()),
                );
                b"Ch"
            }
            FieldTool::Date => {
                d.dict_set(b"WathaeqISODate", V::Bool(true));
                d.dict_set(b"MaxLen", V::Int(10));
                b"Tx"
            }
            _ => b"Tx",
        };
        d.dict_set(b"Type", V::name(b"Annot"));
        d.dict_set(b"Subtype", V::name(b"Widget"));
        d.dict_set(b"FT", V::name(ft));
        d.dict_set(b"F", V::Int(4));
        d.dict_set(b"T", V::text_str(self.name));
        d.dict_set(b"TU", V::text_str(self.name));
        d.dict_set(b"P", V::Ref(pid.0, pid.1));
        d.dict_set(b"Rect", rect);
        d.dict_set(b"Q", V::Int(if self.rtl { 2 } else { 0 }));
        d.dict_set(b"DA", V::text_str(DA));
        d.dict_set(
            b"MK",
            V::Dict(vec![
                (b"BC".to_vec(), V::Array(vec![V::Real(0.3)])),
                (b"BG".to_vec(), V::Array(vec![V::Int(1)])),
            ]),
        );
        let frame = Frame {
            w,
            h,
            border: 1.,
            matrix: None,
            mark: None,
            ops: format!("q 1 g 0.3 G 0.5 0.5 {:.3} {:.3} re B Q\n", w - 1., h - 1.),
        };
        let appearance =
            |on| button_appearance(&frame, FieldKind::CheckBox, &read_style(DA.as_bytes()), on);
        let off = V::obj_ref(builder.try_add_object(appearance(false))?);
        let normal = if self.tool == FieldTool::Tick {
            d.dict_set(b"V", V::name(b"Off"));
            d.dict_set(b"AS", V::name(b"Off"));
            V::Dict(vec![
                (b"Off".to_vec(), off),
                (
                    b"Yes".to_vec(),
                    V::obj_ref(builder.try_add_object(appearance(true))?),
                ),
            ])
        } else {
            off
        };
        d.dict_set(b"AP", V::Dict(vec![(b"N".to_vec(), normal)]));
        Ok(d)
    }
}
const DA: &str = "/WathHelv 0 Tf 0 g";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widgets_have_printable_script_free_appearances() {
        let mut builder = PdfBuilder::try_with_start_after(10).unwrap();
        for (tool, kind) in [
            (FieldTool::Tick, "Btn"),
            (FieldTool::Signature, "Sig"),
            (FieldTool::Date, "Tx"),
            (FieldTool::Choice(vec!["A".into()]), "Ch"),
        ] {
            let design = Design {
                removed: Cell::new(None),
                page: 0,
                name: "Label",
                tool,
                rect: Rect {
                    x: 0.,
                    y: 0.,
                    w: 60.,
                    h: 20.,
                },
                rtl: true,
            };
            let widget = design
                .widget(&mut builder, (3, 0), V::rect(0., 0., 60., 20.), 60., 20.)
                .unwrap();
            assert!(
                matches!(widget.dict_get(b"FT"),Some(V::Name(n)) if n.as_slice()==kind.as_bytes())
            );
            assert!(matches!(widget.dict_get(b"F"), Some(V::Int(4))));
            assert!(matches!(widget.dict_get(b"Q"), Some(V::Int(2))));
            assert!(widget.dict_get(b"AA").is_none());
            assert!(widget.dict_get(b"A").is_none());
            assert!(widget.dict_get(b"TU").is_some());
            let ap = widget.dict_get(b"AP").unwrap().dict_get(b"N").unwrap();
            if kind == "Btn" {
                assert!(matches!(ap.dict_get(b"Off"), Some(V::Ref(_, 0))));
                assert!(matches!(ap.dict_get(b"Yes"), Some(V::Ref(_, 0))));
            } else {
                assert!(matches!(ap, V::Ref(_, 0)));
            }
        }
    }
}
