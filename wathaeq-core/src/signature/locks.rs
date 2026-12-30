// SPDX-License-Identifier: MPL-2.0
//! Restricted AcroForm profile. Every signature is one field with one indirect widget, and
//! other fields are carried along untouched as long as nothing in them can run.
//! Resolve references with their actual generations. Never accept a caller's
//! object ID or a replacement dictionary, including for appearance resources.
use super::{
    appearance::{existing, placement, Placement},
    budget,
    history::History,
    invalid, FieldPlan, FieldSlot,
};
use crate::{
    security::{decode_pdf_hex_gap, decode_pdf_string_bounded, BaseXrefInfo},
    writer::{convert_dict_preserving_refs, convert_maybe_ref_preserving},
    Document, Limits, PdfBuilder, PdfVal as V, Result,
};
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, ObjRef, ObjectIdentifier};
use hayro_syntax::reader::{Reader, ReaderContext, ReaderExt};
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// A signature field and its widget, which are often one object.
struct Slot {
    field: V,
    field_dict: V,
    widget: V,
    widget_dict: V,
    /// The one page that shows the widget.
    page: Option<V>,
}

impl Slot {
    fn ids(&self) -> impl Iterator<Item = u32> {
        let apart = (self.widget != self.field).then_some(&self.widget);
        let ids: Vec<u32> = std::iter::once(&self.field)
            .chain(apart)
            .filter_map(V::as_ref_num)
            .collect();
        ids.into_iter()
    }

    fn dict(&self, id: u32) -> &V {
        if self.field.as_ref_num() == Some(id) {
            &self.field_dict
        } else {
            &self.widget_dict
        }
    }
}

pub(super) struct Forms {
    catalog: V,
    form: V,
    slots: BTreeMap<String, Slot>,
    /// Every name in the form, those of groups and of other fields too.
    names: BTreeSet<String>,
    /// Signed, locked or read-only, or asking for something that is not supported.
    locked: BTreeSet<String>,
    /// There is a signature or a timestamp, in a field or not.
    signed: bool,
}

pub(super) fn reference(id: ObjectIdentifier, info: &BaseXrefInfo) -> Result<V> {
    let gen = u16::try_from(id.gen_number).map_err(|_| invalid("invalid generation"))?;
    if info.obj_gens.get(&id.obj_number) != Some(&gen) {
        return Err(invalid("stale PDF reference"));
    }
    Ok(V::Ref(id.obj_number, gen))
}

fn resolve_dict(doc: &Document, info: &BaseXrefInfo, value: &V, limits: Limits) -> Result<V> {
    match value {
        V::Dict(_) => Ok(value.clone()),
        &V::Ref(n, g) if info.obj_gens.get(&n) == Some(&g) => {
            let dict = doc
                .raw_pdf()
                .xref()
                .get::<Dict<'_>>(ObjectIdentifier::new(n, i32::from(g)))
                .ok_or_else(|| invalid("unresolved dictionary"))?;
            let converted = convert_dict_preserving_refs(&dict, limits.max_depth, &[])?;
            if converted
                .dict_entries()
                .is_none_or(|entries| entries.len() != dict.len())
            {
                return Err(invalid("ambiguous or malformed form dictionary"));
            }
            Ok(converted)
        }
        _ => Err(invalid("expected a live dictionary")),
    }
}

pub(super) fn array(value: Option<&V>) -> Result<&[V]> {
    match value {
        Some(V::Array(a)) => Ok(a),
        _ => Err(invalid("expected a direct array")),
    }
}
/// A field name that a document has. It can be in any script.
pub(super) fn name(value: &V) -> Result<String> {
    let V::Str(raw) = value else {
        return Err(invalid("invalid field name"));
    };
    if raw.len() > MAX_NAME {
        return Err(invalid("invalid field name"));
    }
    let s = decode_pdf_string_bounded(raw, MAX_NAME);
    if s.is_empty() || s.chars().any(char::is_control) {
        return Err(invalid("invalid field name"));
    }
    Ok(s)
}
/// Bytes of a name as they are in the file, which are two for each Arabic letter.
const MAX_NAME: usize = 1024;

/// A name for a new field, which is plainer than what is accepted from others.
fn check_name(s: &str) -> Result<()> {
    if s.is_empty()
        || s.len() > 256
        || !s
            .chars()
            .all(|v| v.is_alphanumeric() || matches!(v, '.' | '_' | '-' | ' '))
    {
        return Err(invalid("invalid signature field key"));
    }
    Ok(())
}
pub(super) fn named(value: &V, key: &[u8], expected: &[u8]) -> bool {
    matches!(value.dict_get(key),Some(V::Name(n)) if n==expected)
}

struct Prior {
    end: usize,
    gap: std::ops::Range<usize>,
    sig: u32,
    certifies: bool,
    locks: Vec<String>,
}

fn prior(bytes: &[u8], widget: &V, sig: &V, root: &V, cert: Option<&V>) -> Result<Prior> {
    let Some(value @ V::Ref(id, _)) = widget.dict_get(b"V") else {
        return Err(invalid("indirect signature required"));
    };
    let [V::Int(0), V::Int(a), V::Int(b), V::Int(c)] = array(sig.dict_get(b"ByteRange"))? else {
        return Err(invalid("invalid signed ranges"));
    };
    let index = |v: i64| usize::try_from(v).map_err(|_| invalid("invalid range offset"));
    let (a, b, c) = (index(*a)?, index(*b)?, index(*c)?);
    let end = b
        .checked_add(c)
        .filter(|&e| e <= bytes.len())
        .ok_or_else(|| invalid("signed length overflow"))?;
    let Some(V::Str(contents)) = sig.dict_get(b"Contents") else {
        return Err(invalid("missing signature contents"));
    };
    if !named(sig, b"Type", b"Sig")
        || contents.is_empty()
        || a == 0
        || a >= b
        || c == 0
        || decode_pdf_hex_gap(&bytes[a..b]).as_ref() != Some(contents)
    {
        return Err(invalid("invalid signature gap"));
    }
    let mut doc_mdp = false;
    let mut field_mdp = None;
    for transform in array(sig.dict_get(b"Reference"))? {
        let params = transform
            .dict_get(b"TransformParams")
            .ok_or_else(|| invalid("missing transform parameters"))?;
        if !named(params, b"V", b"1.2") {
            return Err(invalid("unsupported transform version"));
        }
        if named(transform, b"TransformMethod", b"DocMDP")
            && !doc_mdp
            && params.dict_get(b"P") == Some(&V::Int(2))
        {
            doc_mdp = true;
        } else if named(transform, b"TransformMethod", b"FieldMDP")
            && field_mdp.is_none()
            && transform.dict_get(b"Data") == Some(root)
            && named(params, b"Action", b"Include")
        {
            field_mdp = Some(params);
        } else {
            return Err(invalid("unsupported signature permissions"));
        }
    }
    if doc_mdp != (cert == Some(value)) {
        return Err(invalid("conflicting certification permissions"));
    }
    let mut locks = Vec::new();
    if let Some(params) = field_mdp {
        let lock = widget
            .dict_get(b"Lock")
            .ok_or_else(|| invalid("missing widget lock"))?;
        if !named(lock, b"Action", b"Include")
            || lock.dict_get(b"Fields") != params.dict_get(b"Fields")
        {
            return Err(invalid("inconsistent field locks"));
        }
        for item in array(params.dict_get(b"Fields"))? {
            locks.push(name(item)?);
        }
    } else if !doc_mdp || widget.dict_get(b"Lock").is_some() {
        return Err(invalid("missing FieldMDP"));
    }
    Ok(Prior {
        end,
        gap: a..b,
        sig: *id,
        certifies: doc_mdp,
        locks,
    })
}

// Serialization can turn integral real numbers into integer tokens. Keep
// keys, references, strings, and all non-numeric values exact.
pub(super) fn same_widget_value(a: &V, b: &V) -> bool {
    match (a, b) {
        (V::Int(n), V::Real(r)) | (V::Real(r), V::Int(n)) => {
            // Casting the integer first loses bits above 2^53. The upper
            // bound is exclusive because i64::MAX rounds up to 2^63.
            r.is_finite()
                && r.fract() == 0.0
                && (i64::MIN as f64..9_223_372_036_854_775_808.0_f64).contains(r)
                && *r as i64 == *n
                && (*r as i64) as f64 == *r
        }
        (V::Array(left), V::Array(right)) => {
            left.len() == right.len()
                && left.iter().zip(right).all(|(x, y)| same_widget_value(x, y))
        }
        (V::Dict(left), V::Dict(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|((k, x), (l, y))| k == l && same_widget_value(x, y))
        }
        _ => a == b,
    }
}

#[test]
fn mixed_widget_numbers_must_be_exact_in_both_directions() {
    for (integer, real, equal) in [
        (9_007_199_254_740_993, 9_007_199_254_740_992.0, false),
        (30, 30.0, true),
        (30, 30.0000005, false),
        (i64::MAX, i64::MAX as f64, false),
        (i64::MIN, i64::MIN as f64, true),
    ] {
        let (a, b) = (V::Int(integer), V::Real(real));
        assert_eq!(same_widget_value(&a, &b), equal);
        assert_eq!(same_widget_value(&b, &a), equal);
    }
}

// The candidate has one more revision than the base xref. Validate the newly
// serialized signature and widget under the same recursive conversion and depth
// budget as import, and compare a rewritten widget against the base.
pub(super) fn check_serialized_revision(
    doc: &Document,
    base: &BaseXrefInfo,
    fields: &[u32],
    sig: u32,
) -> Result<()> {
    let limits = doc.limits();
    let convert_live = |id: u32, generation: u16| -> Result<V> {
        let dict = doc
            .raw_pdf()
            .xref()
            .get::<Dict<'_>>(ObjectIdentifier::new(id, i32::from(generation)))
            .ok_or_else(|| invalid("serialized signature object cannot be resolved"))?;
        let converted = convert_dict_preserving_refs(&dict, limits.max_depth, &[])?;
        if converted
            .dict_entries()
            .is_none_or(|entries| entries.len() != dict.len())
        {
            return Err(invalid("ambiguous or malformed serialized dictionary"));
        }
        Ok(converted)
    };
    let _ = convert_live(sig, 0)?;
    for &field in fields {
        let generation = base.obj_gens.get(&field).copied().unwrap_or(0);
        let current = convert_live(field, generation)?;
        if base.obj_gens.contains_key(&field) {
            check_reserved_field(doc, base, 0, field, &current)?;
        }
    }
    Ok(())
}

/// Compare the actual older widget with the current dictionary, excluding
/// just the entries this signing profile fills. Resolve no historical references
/// against the latest xref, which would let a later object shadow the old value.
fn check_reserved_field(
    doc: &Document,
    info: &BaseXrefInfo,
    first_prior: usize,
    field: u32,
    current: &V,
) -> Result<()> {
    let off = info.revisions[first_prior..]
        .iter()
        .find_map(|rev| rev.changes.iter().find(|(id, _)| *id == field))
        .filter(|(_, row)| info.obj_gens.get(&field) == Some(&row.generation()))
        .and_then(|(_, row)| row.offset())
        .ok_or_else(|| invalid("missing prior field allocation"))?;
    let bytes = doc.raw_pdf().data().as_ref();
    let mut reader = Reader::new(&bytes[off..bytes.len().min(off + 128)]);
    reader
        .read_without_context::<u32>()
        .ok_or_else(|| invalid("invalid field header"))?;
    reader.skip_white_spaces_and_comments();
    reader
        .read_without_context::<u32>()
        .ok_or_else(|| invalid("invalid field generation"))?;
    reader.skip_white_spaces_and_comments();
    reader
        .forward_tag(b"obj")
        .ok_or_else(|| invalid("invalid field header"))?;
    reader.skip_white_spaces_and_comments();
    let ctx = ReaderContext::dummy();
    let mut remaining = 1024 * 1024;
    let (dict, _) = crate::security::read_dict_budgeted(
        bytes,
        off + reader.offset(),
        &ctx,
        doc.limits().max_depth,
        &mut remaining,
    )?
    .ok_or_else(|| invalid("invalid prior field dictionary"))?;
    let mut prior = convert_dict_preserving_refs(&dict, doc.limits().max_depth, &[])?;
    let mut bare = current.clone();
    if prior.dict_get(b"V").is_some() || prior.dict_get(b"Lock").is_some() {
        return Err(invalid("reserved field was not blank"));
    }
    // The author's placeholder is on both sides of the change, or on one.
    for key in [b"V".as_slice(), b"AP", b"Lock"] {
        bare.dict_remove(key);
    }
    prior.dict_remove(b"AP");
    if !same_widget_value(&prior, &bare) {
        return Err(invalid("reserved field changed during approval"));
    }
    Ok(())
}

// Reject triggers at the point of attachment. No action, including an
// unresolved reference or a /Next chain, is followed or selectively allowed.
const TRIGGERS: &[&[u8]] = &[b"A", b"AA", b"OpenAction", b"Next"];

// In the outline graph /Next is a sibling link. Reject actions at their
// attachment point, before any /Next inside an action can be interpreted.
fn check_outlines(doc: &Document, info: &BaseXrefInfo, catalog: &V, limits: Limits) -> Result<()> {
    let Some(root) = catalog.dict_get(b"Outlines") else {
        return Ok(());
    };
    let mut pending = vec![root.clone()];
    let mut visited = BTreeSet::new();
    let mut count = 0;
    while let Some(node) = pending.pop() {
        if let V::Ref(id, generation) = &node {
            if !visited.insert((*id, *generation)) {
                continue;
            }
        }
        if count > limits.max_outline_items {
            return Err(budget("outline count exceeded"));
        }
        count += 1;
        let dict = resolve_dict(doc, info, &node, limits)?;
        if [b"A".as_slice(), b"AA", b"OpenAction", b"S"]
            .iter()
            .any(|k| dict.dict_get(k).is_some())
        {
            return Err(invalid("active outline"));
        }
        for link in [b"First".as_slice(), b"Last", b"Next", b"Prev", b"Parent"] {
            if let Some(target) = dict.dict_get(link) {
                if !matches!(target, V::Ref(..)) {
                    return Err(invalid("indirect outline link required"));
                }
                pending.push(target.clone());
            }
        }
    }
    Ok(())
}

struct PageBranch<'a> {
    id: ObjRef,
    kids: Reader<'a>,
    start: usize,
    count: usize,
}

fn page_branch<'a>(id: ObjRef, dict: &Dict<'a>, start: usize) -> Result<PageBranch<'a>> {
    if dict.get::<Name<'_>>(b"Type").as_deref() != Some(b"Pages")
        || !crate::security::strict_dictionary_numbers(dict, &[b"Count"])
    {
        return Err(invalid("invalid Pages node"));
    }
    let count = dict
        .get::<usize>(b"Count")
        .ok_or_else(|| invalid("invalid Pages Count"))?;
    let kids = dict
        .get::<Array<'_>>(b"Kids")
        .ok_or_else(|| invalid("missing Pages Kids"))?;
    Ok(PageBranch {
        id,
        kids: Reader::new(kids.data()),
        start,
        count,
    })
}

// Hayro can recover pages by scanning the xref when the tree is broken.
// Walk the catalog independently and prove both the displayed order and
// the complete inheritance chain of each page before using either.
pub(super) fn check_page_tree(doc: &Document, info: &BaseXrefInfo) -> Result<()> {
    let pdf = doc.raw_pdf();
    let xref = pdf.xref();
    let pages = pdf.pages();
    if pages.len() > doc.limits().max_pages {
        return Err(budget("cannot scan every page"));
    }
    let root = xref
        .get::<Dict<'_>>(xref.root_id())
        .and_then(|catalog| catalog.get_ref(b"Pages"))
        .ok_or_else(|| invalid("missing catalog Pages reference"))?;
    let resolve = |id: ObjRef| {
        reference(id.into(), info)?;
        xref.get::<Dict<'_>>(id.into())
            .ok_or_else(|| invalid("unresolved page tree node"))
    };
    let tree = resolve(root)?;
    if tree.contains_key(b"Parent") {
        return Err(invalid("page tree root has a Parent"));
    }
    let mut seen = HashSet::from([root]);
    let mut stack = vec![page_branch(root, &tree, 0)?];
    let mut index = 0;
    while let Some(parent) = stack.last_mut() {
        parent.kids.skip_white_spaces_and_comments();
        if parent.kids.at_end() {
            if index - parent.start != parent.count {
                return Err(invalid("incorrect Pages Count"));
            }
            stack.pop();
            continue;
        }
        let id = parent
            .kids
            .read_without_context::<ObjRef>()
            .ok_or_else(|| invalid("indirect page tree child required"))?;
        if !seen.insert(id) {
            return Err(invalid("cyclic or repeated page tree node"));
        }
        let node = resolve(id)?;
        if node.get_ref(b"Parent") != Some(parent.id) {
            return Err(invalid("page tree Parent mismatch"));
        }
        if node.get::<Name<'_>>(b"Type").as_deref() == Some(b"Page") {
            if node.contains_key(b"Kids")
                || pages.get(index).and_then(|page| page.raw().obj_id()) != Some(id.into())
            {
                return Err(invalid("page tree disagrees with displayed pages"));
            }
            index += 1;
        } else {
            if stack.len() >= doc.limits().max_depth {
                return Err(budget("page inheritance depth exceeded"));
            }
            stack.push(page_branch(id, &node, index)?);
        }
    }
    if index != pages.len() {
        return Err(invalid("unaccounted displayed pages"));
    }
    Ok(())
}

fn widget_pages(doc: &Document, info: &BaseXrefInfo, limits: Limits) -> Result<BTreeMap<u32, V>> {
    let pdf = doc.raw_pdf();
    let mut pages = BTreeMap::new();
    for page in pdf.pages().iter() {
        let raw = page.raw();
        if TRIGGERS.iter().any(|key| raw.contains_key(key)) {
            return Err(invalid("active page"));
        }
        if !raw.contains_key(b"Annots") {
            continue;
        }
        let arr = raw
            .get::<Array<'_>>(b"Annots")
            .ok_or_else(|| invalid("invalid annotations"))?;
        for (i, item) in arr.raw_iter().enumerate() {
            if i >= limits.max_page_annotations {
                return Err(budget("annotation count exceeded"));
            }
            let (annot, id) = match item {
                MaybeRef::Ref(r) => {
                    reference(r.into(), info)?;
                    let dict = pdf
                        .xref()
                        .get::<Dict<'_>>(r.into())
                        .ok_or_else(|| invalid("unresolved annotation"))?;
                    (dict, Some(r.obj_number))
                }
                MaybeRef::NotRef(hayro_syntax::object::Object::Dict(d)) => (d, None),
                _ => return Err(invalid("malformed annotation")),
            };
            if TRIGGERS.iter().any(|key| annot.contains_key(key)) {
                return Err(invalid("active annotation"));
            }
            if let Some(id) = id {
                let page_id = raw
                    .obj_id()
                    .ok_or_else(|| invalid("indirect page required"))?;
                if pages.insert(id, reference(page_id, info)?).is_some() {
                    return Err(invalid("annotation belongs to multiple page entries"));
                }
            }
        }
    }
    Ok(pages)
}

fn resolve_array(doc: &Document, info: &BaseXrefInfo, value: &V, limits: Limits) -> Result<Vec<V>> {
    let items = match value {
        V::Array(items) => items.clone(),
        &V::Ref(n, g) if info.obj_gens.get(&n) == Some(&g) => {
            let list = doc
                .raw_pdf()
                .xref()
                .get::<Array<'_>>(ObjectIdentifier::new(n, i32::from(g)))
                .ok_or_else(|| invalid("unresolved array"))?;
            list.raw_iter()
                .map(|item| convert_maybe_ref_preserving(item, 0, limits.max_depth))
                .collect::<Result<_>>()?
        }
        _ => return Err(invalid("expected a live array")),
    };
    if items.len() > limits.max_objects.min(4096) {
        return Err(budget("field count exceeds budget"));
    }
    Ok(items)
}

/// What a field takes over from the one above it.
#[derive(Clone, Copy)]
struct Above<'a> {
    field: &'a V,
    name: &'a str,
    kind: &'a [u8],
    flags: i64,
}

/// Reads the tree of fields. Whatever can run, or does not say plainly what it belongs to,
/// ends the walk. A signature slot that only cannot be used is noted as blocked.
struct Walk<'a> {
    doc: &'a Document,
    info: &'a BaseXrefInfo,
    limits: Limits,
    pages: &'a BTreeMap<u32, V>,
    compressed: &'a HashSet<u32>,
    seen: BTreeSet<u32>,
    names: BTreeSet<String>,
    slots: BTreeMap<String, Slot>,
    blocked: BTreeSet<String>,
    /// Not visible and printable on exactly one page.
    hidden: BTreeSet<String>,
    signed: Vec<String>,
}

impl Walk<'_> {
    /// One field or widget, seen only once in the whole form and nowhere else.
    fn enter(&mut self, item: &V, above: Option<&V>) -> Result<V> {
        let &V::Ref(id, _) = item else {
            return Err(invalid("indirect field required"));
        };
        if !self.seen.insert(id) {
            return Err(invalid("duplicate field reference"));
        }
        if self.seen.len() > self.limits.max_objects.min(4096) {
            return Err(budget("field count exceeds budget"));
        }
        let dict = resolve_dict(self.doc, self.info, item, self.limits)?;
        if TRIGGERS.iter().any(|key| dict.dict_get(key).is_some()) {
            return Err(invalid("unsupported field actions"));
        }
        if dict.dict_get(b"Parent") != above {
            return Err(invalid("field Parent mismatch"));
        }
        Ok(dict)
    }

    fn visit(&mut self, item: &V, above: Option<Above<'_>>, depth: usize) -> Result<()> {
        if depth > self.limits.max_depth.min(32) {
            return Err(budget("field depth"));
        }
        let field = self.enter(item, above.map(|a| a.field))?;
        let own = name(
            field
                .dict_get(b"T")
                .ok_or_else(|| invalid("unnamed field"))?,
        )?;
        let key = match above {
            Some(a) => format!("{}.{own}", a.name),
            None => own,
        };
        if key.len() > 4 * MAX_NAME || !self.names.insert(key.clone()) {
            return Err(invalid("duplicate field name"));
        }
        let kind = match field.dict_get(b"FT") {
            Some(V::Name(kind)) => kind.as_slice(),
            None => above.map_or(&b""[..], |a| a.kind),
            _ => return Err(invalid("invalid field type")),
        };
        let flags = match field.dict_get(b"Ff") {
            Some(V::Int(flags)) => *flags,
            None => above.map_or(0, |a| a.flags),
            _ => return Err(invalid("invalid field flags")),
        };
        let kids = match field.dict_get(b"Kids") {
            None => Vec::new(),
            Some(kids) => resolve_array(self.doc, self.info, kids, self.limits)?,
        };
        let mut nested = 0;
        for kid in &kids {
            let dict = resolve_dict(self.doc, self.info, kid, self.limits)?;
            nested += usize::from(dict.dict_get(b"T").is_some());
        }
        if nested > 0 {
            if nested != kids.len() || named(&field, b"Subtype", b"Widget") {
                return Err(invalid("field mixes widgets and other fields"));
            }
            let here = Above {
                field: item,
                name: &key,
                kind,
                flags,
            };
            for kid in &kids {
                self.visit(kid, Some(here), depth + 1)?;
            }
            return Ok(());
        }

        let mut widgets = Vec::new();
        for kid in &kids {
            let widget = self.enter(kid, Some(item))?;
            if !named(&widget, b"Subtype", b"Widget") || widget.dict_get(b"Kids").is_some() {
                return Err(invalid("unsupported field hierarchy"));
            }
            widgets.push((kid.clone(), widget));
        }
        if named(&field, b"Subtype", b"Widget") {
            if !widgets.is_empty() {
                return Err(invalid("unsupported field hierarchy"));
            }
            widgets.push((item.clone(), field.clone()));
        }
        match kind {
            b"Tx" | b"Btn" | b"Ch" => return Ok(()),
            b"Sig" => {}
            _ => return Err(invalid("unsupported field type")),
        }

        let signed = field.dict_get(b"V").is_some();
        let single = widgets.len() == 1;
        let (widget, widget_dict) = widgets.pop().unwrap_or((V::Null, V::Null));
        let page = widget
            .as_ref_num()
            .and_then(|id| self.pages.get(&id))
            .filter(|page| widget_dict.dict_get(b"P").is_none_or(|p| p == *page))
            .cloned();
        // Invisible, hidden and no-view widgets cannot show what is signed in them.
        let shown = matches!(widget_dict.dict_get(b"F"), Some(V::Int(f))
            if f & (0x01 | 0x02 | 0x04 | 0x20) == 0x04);
        if !single || !shown || page.is_none() {
            self.hidden.insert(key.clone());
            self.blocked.insert(key.clone());
        }
        let slot = Slot {
            field: item.clone(),
            field_dict: field.clone(),
            widget,
            widget_dict,
            page,
        };
        if signed {
            self.signed.push(key.clone());
        } else {
            if slot.ids().any(|id| self.compressed.contains(&id)) {
                // Historical approvals compare the exact prior indirect dictionary.
                return Err(invalid("compressed reserved signature widget"));
            }
            if flags & 1 != 0
                || [b"Lock".as_slice(), b"SV"]
                    .iter()
                    .any(|k| field.dict_get(k).is_some())
            {
                self.blocked.insert(key.clone());
            }
        }
        self.slots.insert(key, slot);
        Ok(())
    }
}

/// Whether the permissions are of a kind that this app never writes, and that only the replay of
/// all revisions knows.
fn wider(transform: &V) -> bool {
    let Some(params) = transform.dict_get(b"TransformParams") else {
        return false;
    };
    (named(transform, b"TransformMethod", b"DocMDP") && params.dict_get(b"P") != Some(&V::Int(2)))
        || (named(transform, b"TransformMethod", b"FieldMDP")
            && !named(params, b"Action", b"Include"))
}

/// Whether every signature has the permissions that this app writes, with nothing between one
/// and the next. Then the strictest rules apply.
fn own_history(
    doc: &Document,
    info: &BaseXrefInfo,
    verified: &History,
    catalog: &V,
    slots: &BTreeMap<String, Slot>,
    signed: &[String],
    limits: Limits,
) -> Result<bool> {
    // A timestamp without a field is not among the signed ones.
    if catalog.dict_get(b"DSS").is_some() || signed.len() != verified.signatures.len() {
        return Ok(false);
    }
    let mut oldest = 0;
    for key in signed {
        let value = slots[key].field_dict.dict_get(b"V");
        let Some(id) = value.and_then(V::as_ref_num) else {
            return Err(invalid("indirect signature required"));
        };
        let sig = resolve_dict(doc, info, value.unwrap_or(&V::Null), limits)?;
        let Some(reference) = sig.dict_get(b"Reference") else {
            return Ok(false);
        };
        if named(&sig, b"Type", b"DocTimeStamp")
            || matches!(reference, V::Array(all) if all.iter().any(wider))
        {
            return Ok(false);
        }
        let place = info
            .revisions
            .iter()
            .position(|rev| rev.changes.iter().any(|(n, _)| *n == id));
        oldest = oldest.max(place.unwrap_or(usize::MAX));
    }
    Ok(oldest.saturating_add(1) == signed.len())
}

/// A history in which each revision after the first signature is one more approval.
struct Revisions<'a> {
    doc: &'a Document,
    info: &'a BaseXrefInfo,
    verified: &'a History,
    catalog: &'a V,
    root: &'a V,
    slots: &'a BTreeMap<String, Slot>,
    names: &'a BTreeSet<String>,
    limits: Limits,
}

impl Revisions<'_> {
    /// The fields that the signatures lock.
    fn check(&self, signed: &[String]) -> Result<BTreeSet<String>> {
        let (info, verified) = (self.info, self.verified);
        let bytes = self.doc.raw_pdf().data().as_ref();
        let cert = match self.catalog.dict_get(b"Perms") {
            None => None,
            Some(V::Dict(d)) if d.len() == 1 && d[0].0 == b"DocMDP" => Some(&d[0].1),
            _ => return Err(invalid("unsupported catalog permissions")),
        };
        let mut history = Vec::new();
        for key in signed {
            let field = &self.slots[key].field_dict;
            let value = field
                .dict_get(b"V")
                .ok_or_else(|| invalid("missing signature"))?;
            let sig = resolve_dict(self.doc, info, value, self.limits)?;
            history.push((key, prior(bytes, field, &sig, self.root, cert)?));
        }
        history.sort_by_key(|(_, p)| p.end);
        if cert.is_some() != history.first().is_some_and(|(_, p)| p.certifies) {
            return Err(invalid("unaccounted signatures or certification"));
        }
        let mut locked = BTreeSet::new();
        let mut last = 0;
        for (i, (key, p)) in history.iter().enumerate() {
            let slot = &self.slots[*key];
            let idx = history.len() - 1 - i;
            let rev = &info.revisions[idx];
            let here = |id| {
                rev.changes
                    .iter()
                    .find(|(n, _)| *n == id)
                    .and_then(|(_, row)| row.offset())
            };
            if p.end <= last
                || (idx == 0 && p.end != bytes.len())
                || !verified.ends[&rev.offset].contains(&p.end)
                || !here(p.sig).is_some_and(|off| {
                    off >= last
                        && off < p.gap.start
                        && verified.signatures.get(&off) == Some(&p.gap)
                })
                || p.gap.end > rev.offset
                || (i > 0 && p.certifies)
                || locked.contains(*key)
            {
                return Err(invalid("incompatible signature history"));
            }
            if i > 0 {
                for id in slot.ids() {
                    check_reserved_field(self.doc, info, idx + 1, id, slot.dict(id))?;
                    if verified
                        .first_allocation
                        .get(&id)
                        .is_none_or(|&first| first <= idx)
                        || here(id).is_none()
                    {
                        return Err(invalid("forbidden changes after signing"));
                    }
                }
                let previous = &info.revisions[idx + 1];
                // No catalog/page rewrites, object reuse, free entries, or changes
                // to earlier signatures, fonts, stamps or appearance streams.
                if rev.root != previous.root
                    || rev.info != previous.info
                    || rev.changes.iter().any(|&(id, row)| {
                        let fresh = verified.first_allocation.get(&id) == Some(&idx)
                            && id >= previous.size
                            && row.generation() == 0;
                        (!fresh && !slot.ids().any(|own| own == id))
                            || row.offset().is_none_or(|v| v < last)
                    })
                {
                    return Err(invalid("forbidden changes after signing"));
                }
            }
            locked.insert((*key).clone());
            for name in &p.locks {
                // The name of a group locks all that is in it.
                let inside = format!("{name}.");
                let covered: Vec<_> = self
                    .names
                    .iter()
                    .filter(|n| *n == name || n.starts_with(&inside))
                    .cloned()
                    .collect();
                if covered.is_empty() {
                    return Err(invalid("unknown locked field"));
                }
                locked.extend(covered);
            }
            last = p.end;
        }
        Ok(locked)
    }
}

impl Forms {
    pub(super) fn inspect(
        doc: &Document,
        info: &BaseXrefInfo,
        verified: &History,
        limits: Limits,
    ) -> Result<Self> {
        let pdf = doc.raw_pdf();
        let root = reference(pdf.xref().root_id(), info)?;
        let catalog = resolve_dict(doc, info, &root, limits)?;
        if TRIGGERS.iter().any(|key| catalog.dict_get(key).is_some()) {
            return Err(invalid("active catalog"));
        }
        check_outlines(doc, info, &catalog, limits)?;
        let pages = widget_pages(doc, info, limits)?;
        let mut form = match catalog.dict_get(b"AcroForm") {
            None => V::Dict(Vec::new()),
            Some(val) => resolve_dict(doc, info, val, limits)?,
        };
        if TRIGGERS.iter().any(|key| form.dict_get(key).is_some())
            || form.dict_get(b"XFA").is_some()
            || form.dict_get(b"NeedAppearances") == Some(&V::Bool(true))
        {
            return Err(invalid("unsupported dynamic form"));
        }
        let entries = match form.dict_get(b"Fields") {
            None => Vec::new(),
            Some(list) => resolve_array(doc, info, list, limits)?,
        };
        form.dict_set(b"Fields", V::Array(entries.clone()));
        let mut walk = Walk {
            doc,
            info,
            limits,
            pages: &pages,
            compressed: &verified.compressed,
            seen: BTreeSet::new(),
            names: BTreeSet::new(),
            slots: BTreeMap::new(),
            blocked: BTreeSet::new(),
            hidden: BTreeSet::new(),
            signed: Vec::new(),
        };
        for item in &entries {
            walk.visit(item, None, 0)?;
        }
        let Walk {
            names,
            slots,
            blocked,
            hidden,
            signed,
            ..
        } = walk;
        let total = verified.signatures.len();
        if signed.len() > total || total != doc.security_report().signatures.len() {
            return Err(invalid("unaccounted signatures or certification"));
        }
        let mut locked = blocked;
        if total > 0 {
            let settled = if own_history(doc, info, verified, &catalog, &slots, &signed, limits)? {
                if signed.iter().any(|key| hidden.contains(key)) {
                    return Err(invalid(
                        "widget must be visible and printable on exactly one page",
                    ));
                }
                let history = Revisions {
                    doc,
                    info,
                    verified,
                    catalog: &catalog,
                    root: &root,
                    slots: &slots,
                    names: &names,
                    limits,
                };
                history.check(&signed)?
            } else {
                // Another app signed, or validation material came in between. The replay of all
                // revisions decides, and it knows only what it can prove to be harmless.
                super::report::settled(pdf.data().as_ref(), info, signed.len(), limits)?
                    .into_iter()
                    .collect()
            };
            locked.extend(settled);
            locked.extend(signed.iter().cloned());
        }
        Ok(Self {
            catalog,
            form,
            slots,
            names,
            locked,
            signed: total > 0,
        })
    }

    pub(super) fn apply(
        &self,
        base: &super::VerifiedBase,
        builder: &mut PdfBuilder,
        plan: &FieldPlan,
        sig_id: u32,
        exact: bool,
    ) -> Result<Applied> {
        if self.signed
            && (plan.certify
                || !plan.reserve.is_empty()
                || !self.slots.contains_key(&plan.slot.name))
        {
            return Err(invalid("only preallocated approvals are permitted"));
        }
        if self.locked.contains(&plan.slot.name) {
            return Err(invalid("field already signed or locked"));
        }
        let root = base.root()?;
        let mut refs = array(self.form.dict_get(b"Fields"))?.to_vec();
        let mut names = self.names.clone();
        if names.len() + plan.reserve.len() + usize::from(!names.contains(&plan.slot.name)) > 4096 {
            return Err(budget("too many signature fields"));
        }
        let mut allocate = |slot: &FieldSlot, place: &Placement| -> Result<u32> {
            check_name(&slot.name)?;
            if !names.insert(slot.name.clone()) {
                return Err(invalid("duplicate field name"));
            }
            let page = base.page_ref(slot.page)?;
            let id = builder.try_add_object(V::Dict(vec![
                (b"Type".to_vec(), V::name(b"Annot")),
                (b"Subtype".to_vec(), V::name(b"Widget")),
                (b"FT".to_vec(), V::name(b"Sig")),
                (b"T".to_vec(), V::text_str(&slot.name)),
                (b"F".to_vec(), V::Int(4)),
                (b"P".to_vec(), page.clone()),
                (b"Rect".to_vec(), place.rect.clone()),
            ]))?;
            refs.push(V::obj_ref(id));
            append_annotation(base, builder, slot.page, page, id)?;
            Ok(id)
        };
        for slot in &plan.reserve {
            allocate(slot, &placement(base, slot)?)?;
        }
        let (field, widget, place) = if let Some(slot) = self.slots.get(&plan.slot.name) {
            let page = base.page_ref(plan.slot.page)?;
            let place = if exact {
                existing(base, plan.slot.page, slot.widget_dict.dict_get(b"Rect"))?
            } else {
                placement(base, &plan.slot)?
            };
            if slot.page.as_ref() != Some(&page)
                || !matches_rect(slot.widget_dict.dict_get(b"Rect"), &place.rect)
            {
                return Err(invalid(
                    "reserved widget does not match the approved page and rectangle",
                ));
            }
            let id = |v: &V| {
                v.as_ref_num()
                    .ok_or_else(|| invalid("indirect field required"))
            };
            let (field, widget) = (id(&slot.field)?, id(&slot.widget)?);
            builder.set_object(widget, slot.widget_dict.clone());
            builder.set_object(field, slot.field_dict.clone());
            (field, widget, place)
        } else if exact {
            return Err(invalid("the signature field is no longer there"));
        } else {
            let place = placement(base, &plan.slot)?;
            let id = allocate(&plan.slot, &place)?;
            (id, id, place)
        };

        if !self.signed {
            let mut catalog = self.catalog.clone();
            let mut form = self.form.clone();
            form.dict_set(b"SigFlags", V::Int(3));
            form.dict_set(b"NeedAppearances", V::Bool(false));
            form.dict_set(b"Fields", V::Array(refs));
            catalog.dict_set(b"AcroForm", V::obj_ref(builder.try_add_object(form)?));
            if plan.certify {
                catalog.dict_set(
                    b"Perms",
                    V::Dict(vec![(b"DocMDP".to_vec(), V::obj_ref(sig_id))]),
                );
            }
            builder.set_object(root.as_ref_num().unwrap(), catalog);
        }
        let mut included = BTreeSet::from([plan.slot.name.clone()]);
        for key in &plan.lock_fields {
            if !names.contains(key) || self.locked.contains(key) || !included.insert(key.clone()) {
                return Err(invalid("invalid settled field"));
            }
        }
        let list = V::Array(included.iter().map(|s| V::text_str(s)).collect());
        let dict = builder.get_object_mut(field).unwrap();
        dict.dict_set(b"V", V::obj_ref(sig_id));
        dict.dict_set(
            b"Lock",
            V::Dict(vec![
                (b"Type".to_vec(), V::name(b"SigFieldLock")),
                (b"Action".to_vec(), V::name(b"Include")),
                (b"Fields".to_vec(), list.clone()),
            ]),
        );
        let mut transforms = Vec::new();
        if plan.certify {
            let mut doc = transform(b"DocMDP");
            doc.dict_set(b"TransformParams", params(vec![(b"P".to_vec(), V::Int(2))]));
            transforms.push(doc);
        }
        let mut lock = transform(b"FieldMDP");
        lock.dict_set(b"Data", root);
        lock.dict_set(
            b"TransformParams",
            params(vec![
                (b"Action".to_vec(), V::name(b"Include")),
                (b"Fields".to_vec(), list),
            ]),
        );
        transforms.push(lock);
        Ok(Applied {
            field,
            widget,
            place,
            transforms: V::Array(transforms),
        })
    }
}

/// The objects of the slot that takes the signature.
pub(super) struct Applied {
    pub field: u32,
    pub widget: u32,
    pub place: Placement,
    pub transforms: V,
}

fn transform(method: &[u8]) -> V {
    V::Dict(vec![
        (b"Type".to_vec(), V::name(b"SigRef")),
        (b"TransformMethod".to_vec(), V::name(method)),
    ])
}
fn params(mut entries: Vec<(Vec<u8>, V)>) -> V {
    entries.push((b"Type".to_vec(), V::name(b"TransformParams")));
    entries.push((b"V".to_vec(), V::name(b"1.2")));
    V::Dict(entries)
}

fn matches_rect(actual: Option<&V>, expected: &V) -> bool {
    let (Some(V::Array(actual)), V::Array(expected)) = (actual, expected) else {
        return false;
    };
    actual.len() == 4
        && actual.iter().zip(expected).all(|(a, b)| {
            a.as_f64()
                .zip(b.as_f64())
                .is_some_and(|(x, y)| (x - y).abs() <= 1e-6)
        })
}

fn annotations(base: &super::VerifiedBase, page: usize) -> Result<Vec<V>> {
    let raw = base.doc.raw_pdf().pages()[page].raw();
    if !raw.contains_key(b"Annots") {
        return Ok(Vec::new());
    }
    let arr = raw
        .get::<Array<'_>>(b"Annots")
        .ok_or_else(|| invalid("invalid annotations"))?;
    let mut refs = Vec::new();
    for item in arr.raw_iter() {
        if refs.len() >= base.limits.max_page_annotations {
            return Err(budget("annotation count exceeded"));
        }
        if !matches!(item, MaybeRef::Ref(_)) {
            return Err(invalid("indirect annotations required"));
        }
        refs.push(convert_maybe_ref_preserving(
            item,
            0,
            base.limits.max_depth,
        )?);
    }
    Ok(refs)
}

fn append_annotation(
    base: &super::VerifiedBase,
    builder: &mut PdfBuilder,
    page: usize,
    page_ref: V,
    id: u32,
) -> Result<()> {
    let number = page_ref.as_ref_num().unwrap();
    if builder.get_object(number).is_none() {
        let mut dict = convert_dict_preserving_refs(
            base.doc.raw_pdf().pages()[page].raw(),
            base.limits.max_depth,
            &[b"Annots"],
        )?;
        dict.dict_set(b"Annots", V::Array(annotations(base, page)?));
        builder.set_object(number, dict);
    }
    let page = builder.get_object_mut(number).unwrap();
    let Some(V::Array(mut refs)) = page.dict_remove(b"Annots") else {
        return Err(invalid("invalid page annotations"));
    };
    if refs.len() >= base.limits.max_page_annotations {
        return Err(budget("annotation count exceeded"));
    }
    refs.push(V::obj_ref(id));
    page.dict_set(b"Annots", V::Array(refs));
    Ok(())
}
