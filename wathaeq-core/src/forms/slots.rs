// SPDX-License-Identifier: MPL-2.0
//! The places that a document has for signatures, on every page.
use super::{acro_form, lineage, obj_id, Reader, MAX_WIDGETS, READ_ONLY};
use crate::{Document, Rect};
use hayro_syntax::object::{
    Array as HArray, Dict as HDict, MaybeRef, Name as HName, ObjectIdentifier, Rect as HRect,
};
use std::collections::HashMap;

/// A signature field with its box on a page.
#[derive(Clone, Debug, PartialEq)]
pub struct SignatureSlot {
    /// The full name, in any script. Parts are joined with dots.
    pub name: String,
    pub page: usize,
    /// On the displayed page, in points from its top left.
    pub rect: Rect,
    /// Number and generation of the field, and of its box. They are often one object.
    pub field: (u32, u16),
    pub widget: (u32, u16),
    pub signed: bool,
    /// Read-only, locked by a signature, hidden, or with conditions that cannot be met here.
    pub locked: bool,
}

impl SignatureSlot {
    /// Whether it can still take a signature.
    pub fn is_open(&self) -> bool {
        !self.signed && !self.locked
    }
}

/// The field names that a signed field locks. `None` stands for all of them.
fn locks(reader: &Reader, field: &HDict<'_>) -> Option<Vec<String>> {
    let Some(lock) = field.get::<HDict<'_>>(b"Lock") else {
        return Some(Vec::new());
    };
    if lock
        .get::<HName<'_>>(b"Action")
        .is_none_or(|a| a.as_ref() != b"Include")
    {
        return None;
    }
    let names = lock.get::<HArray<'_>>(b"Fields")?;
    Some(
        names
            .iter::<hayro_syntax::object::String<'_>>()
            .take(4096)
            .filter_map(|s| reader.decode(s.as_bytes()))
            .collect(),
    )
}

impl Document {
    /// The signature fields that have a box on a page, in the order of the pages. Whether one of
    /// them can really be signed is decided when the document is prepared for it.
    pub fn signature_slots(&self) -> Vec<SignatureSlot> {
        let mut slots: Vec<SignatureSlot> = Vec::new();
        if acro_form(self).is_none() {
            return slots;
        }
        let limits = self.limits();
        let reader = Reader::new(limits);
        let xref = self.raw_pdf().xref();
        let mut settled = Vec::new();
        let mut all = false;
        let mut seen = 0usize;
        'pages: for (page, raw) in self.raw_pdf().pages().iter().enumerate() {
            let Some(annots) = raw.raw().get::<HArray<'_>>(b"Annots") else {
                continue;
            };
            for item in annots.raw_iter().take(limits.max_page_annotations) {
                let MaybeRef::Ref(r) = item else { continue };
                let object: ObjectIdentifier = r.into();
                let Some(id) = obj_id(object) else { continue };
                let Some(widget) = xref.get::<HDict<'_>>(object) else {
                    continue;
                };
                if widget
                    .get::<HName<'_>>(b"Subtype")
                    .is_none_or(|n| n.as_ref() != b"Widget")
                {
                    continue;
                }
                seen += 1;
                if seen > MAX_WIDGETS {
                    break 'pages;
                }
                let chain = lineage(&widget);
                if chain
                    .iter()
                    .find_map(|d| d.get::<HName<'_>>(b"FT"))
                    .is_none_or(|kind| kind.as_ref() != b"Sig")
                {
                    continue;
                }
                // A box without a name of its own belongs to its parent.
                let holder = if widget.contains_key(b"T") || chain.len() < 2 {
                    &chain[0]
                } else {
                    &chain[1]
                };
                let field = if std::ptr::eq(holder, &chain[0]) {
                    Some(id)
                } else {
                    holder.obj_id().and_then(obj_id)
                };
                let Some(field) = field else { continue };
                let mut names: Vec<String> =
                    chain.iter().filter_map(|d| reader.text(d, b"T")).collect();
                if reader.spent() {
                    break 'pages;
                }
                names.reverse();
                let Some(r) = widget.get::<HRect>(b"Rect") else {
                    continue;
                };
                let quad = [r.x0, r.y1, r.x1, r.y1, r.x0, r.y0, r.x1, r.y0];
                let Ok(rect) = self.quad_display(page, &quad) else {
                    continue;
                };
                let signed = holder.get::<HDict<'_>>(b"V").is_some();
                if signed {
                    match locks(&reader, holder) {
                        Some(more) => settled.extend(more),
                        None => all = true,
                    }
                }
                let flags = chain
                    .iter()
                    .find_map(|d| d.get::<i32>(b"Ff"))
                    .map_or(0, i64::from);
                // Shown and printed, and not invisible, hidden or kept off the screen.
                let shown = widget.get::<i32>(b"F").unwrap_or(0) & 0x27 == 4;
                slots.push(SignatureSlot {
                    name: names.join("."),
                    page,
                    rect,
                    field,
                    widget: id,
                    signed,
                    locked: flags & READ_ONLY != 0
                        || !shown
                        || !signed && (holder.contains_key(b"Lock") || holder.contains_key(b"SV")),
                });
            }
        }
        for slot in &mut slots {
            slot.locked |= all
                || settled.iter().any(|name| {
                    slot.name
                        .strip_prefix(name.as_str())
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
                });
        }
        // One field on several pages has no single place to sign in.
        let mut boxes: HashMap<(u32, u16), usize> = HashMap::new();
        for slot in &slots {
            *boxes.entry(slot.field).or_default() += 1;
        }
        for slot in &mut slots {
            slot.locked |= boxes[&slot.field] > 1;
        }
        slots
    }
}
