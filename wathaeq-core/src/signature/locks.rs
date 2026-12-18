// SPDX-License-Identifier: MPL-2.0
//! Restricted AcroForm profile. Only flat, indirect widgets can be filled.
//! Resolve references with their actual generations. Never accept a caller's
//! object ID or a replacement dictionary, including for appearance resources.
use super::{
    appearance::{placement, Placement},
    budget,
    history::History,
    invalid, FieldPlan, FieldSlot,
};
use crate::{
    security::{decode_pdf_hex_gap, BaseXrefInfo},
    writer::{convert_dict_preserving_refs, convert_maybe_ref_preserving},
    Document, Limits, PdfBuilder, PdfVal as V, Result,
};
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, ObjRef, ObjectIdentifier};
use hayro_syntax::reader::{Reader, ReaderContext, ReaderExt};
use std::collections::{BTreeMap, BTreeSet, HashSet};

pub(super) struct Forms {
    catalog: V,
    form: V,
    fields: BTreeMap<String, (V, V)>,
    locked: BTreeSet<String>,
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
pub(super) fn name(value: &V) -> Result<String> {
    let V::Str(raw) = value else {
        return Err(invalid("invalid field name"));
    };
    let s = std::str::from_utf8(raw).map_err(|_| invalid("invalid field name"))?;
    check_name(s)?;
    Ok(s.to_owned())
}
fn check_name(s: &str) -> Result<()> {
    if s.is_empty()
        || s.len() > 128
        || !s
            .bytes()
            .all(|v| v.is_ascii_alphanumeric() || matches!(v, b'.' | b'_' | b'-'))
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
    field: u32,
    sig: u32,
    certifies: bool,
    locks: Vec<String>,
}

fn prior(
    bytes: &[u8],
    field: u32,
    widget: &V,
    sig: &V,
    root: &V,
    cert: Option<&V>,
) -> Result<Prior> {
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
        field,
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
    field: u32,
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
    let generation = base.obj_gens.get(&field).copied().unwrap_or(0);
    let current = convert_live(field, generation)?;
    if base.obj_gens.contains_key(&field) {
        check_reserved_field(doc, base, 0, field, &current)?;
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
    let prior = convert_dict_preserving_refs(&dict, doc.limits().max_depth, &[])?;
    let mut bare = current.clone();
    for key in [b"V".as_slice(), b"AP", b"Lock"] {
        bare.dict_remove(key);
    }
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
        let form = match catalog.dict_get(b"AcroForm") {
            None => V::Dict(vec![(b"Fields".to_vec(), V::Array(Vec::new()))]),
            Some(val) => resolve_dict(doc, info, val, limits)?,
        };
        if TRIGGERS.iter().any(|key| form.dict_get(key).is_some())
            || form.dict_get(b"XFA").is_some()
            || form.dict_get(b"NeedAppearances") == Some(&V::Bool(true))
        {
            return Err(invalid("unsupported dynamic form"));
        }
        let cert = match catalog.dict_get(b"Perms") {
            None => None,
            Some(V::Dict(d)) if d.len() == 1 && d[0].0 == b"DocMDP" => Some(&d[0].1),
            _ => return Err(invalid("unsupported catalog permissions")),
        };
        let mut fields = BTreeMap::new();
        let mut history = Vec::new();
        let entries = array(form.dict_get(b"Fields"))?;
        if entries.len() > limits.max_objects.min(4096) {
            return Err(budget("field count exceeds budget"));
        }
        let mut seen = BTreeSet::new();
        for item in entries {
            let &V::Ref(id, _) = item else {
                return Err(invalid("indirect field required"));
            };
            if !seen.insert(id) {
                return Err(invalid("duplicate field reference"));
            }
            let field = resolve_dict(doc, info, item, limits)?;
            if !named(&field, b"FT", b"Sig")
                || !named(&field, b"Subtype", b"Widget")
                || [b"Parent".as_slice(), b"Kids", b"AA", b"A", b"SV"]
                    .iter()
                    .any(|k| field.dict_get(k).is_some())
            {
                return Err(invalid("unsupported field hierarchy or actions"));
            }
            let Some(V::Int(flags)) = field.dict_get(b"F") else {
                return Err(invalid("missing widget flags"));
            };
            if flags & (0x01 | 0x02 | 0x04 | 0x20) != 0x04
                || pages
                    .get(&id)
                    .is_none_or(|page| field.dict_get(b"P") != Some(page))
            {
                return Err(invalid(
                    "widget must be visible and printable on exactly one page",
                ));
            }
            let key = name(
                field
                    .dict_get(b"T")
                    .ok_or_else(|| invalid("unnamed field"))?,
            )?;
            if let Some(value) = field.dict_get(b"V") {
                if history.len() >= info.revisions.len() {
                    return Err(invalid("multiple signatures in one revision"));
                }
                let sig = resolve_dict(doc, info, value, limits)?;
                history.push((
                    key.clone(),
                    prior(pdf.data().as_ref(), id, &field, &sig, &root, cert)?,
                ));
            } else if verified.compressed.contains(&id) {
                // Historical approvals compare the exact prior indirect dictionary.
                return Err(invalid("compressed reserved signature widget"));
            } else if field.dict_get(b"Lock").is_some()
                || field.dict_get(b"AP").is_some()
                || field.dict_get(b"Ff").is_some_and(|f| f != &V::Int(0))
            {
                return Err(invalid("reserved widget is not blank and writable"));
            }
            if fields.insert(key, (item.clone(), field)).is_some() {
                return Err(invalid("duplicate field name"));
            }
        }
        history.sort_by_key(|(_, p)| p.end);
        if history.len() != verified.signatures.len()
            || history.len() != doc.security_report().signatures.len()
            || cert.is_some() != history.first().is_some_and(|(_, p)| p.certifies)
        {
            return Err(invalid("unaccounted signatures or certification"));
        }
        let signed = !history.is_empty();
        let mut locked = BTreeSet::new();
        let mut last = 0;
        for (i, (key, p)) in history.iter().enumerate() {
            let idx = history.len() - 1 - i;
            let rev = &info.revisions[idx];
            let here = |id| {
                rev.changes
                    .iter()
                    .find(|(n, _)| *n == id)
                    .and_then(|(_, row)| row.offset())
            };
            if p.end <= last
                || (idx == 0 && p.end != pdf.data().as_ref().len())
                || !verified.ends[&rev.offset].contains(&p.end)
                || !here(p.sig).is_some_and(|off| {
                    off >= last
                        && off < p.gap.start
                        && verified.signatures.get(&off) == Some(&p.gap)
                })
                || p.gap.end > rev.offset
                || (i > 0 && p.certifies)
                || locked.contains(key)
            {
                return Err(invalid("incompatible signature history"));
            }
            if i > 0 {
                check_reserved_field(doc, info, idx + 1, p.field, &fields[key].1)?;
                let previous = &info.revisions[idx + 1];
                // No catalog/page rewrites, object reuse, free entries, or changes
                // to earlier signatures, fonts, stamps or appearance streams.
                if rev.root != previous.root
                    || rev.info != previous.info
                    || verified
                        .first_allocation
                        .get(&p.field)
                        .is_none_or(|&first| first <= idx)
                    || here(p.field).is_none()
                    || rev.changes.iter().any(|&(id, row)| {
                        let fresh = verified.first_allocation.get(&id) == Some(&idx)
                            && id >= previous.size
                            && row.generation() == 0;
                        (!fresh && id != p.field) || row.offset().is_none_or(|v| v < last)
                    })
                {
                    return Err(invalid("forbidden changes after signing"));
                }
            }
            locked.insert(key.clone());
            for name in &p.locks {
                if !fields.contains_key(name) {
                    return Err(invalid("unknown locked field"));
                }
                locked.insert(name.clone());
            }
            last = p.end;
        }
        Ok(Self {
            catalog,
            form,
            fields,
            locked,
            signed,
        })
    }

    pub(super) fn apply(
        &self,
        base: &super::VerifiedBase,
        builder: &mut PdfBuilder,
        plan: &FieldPlan,
        sig_id: u32,
    ) -> Result<(u32, Placement, V)> {
        if self.signed
            && (plan.certify
                || !plan.reserve.is_empty()
                || !self.fields.contains_key(&plan.slot.name))
        {
            return Err(invalid("only preallocated approvals are permitted"));
        }
        if self.locked.contains(&plan.slot.name) {
            return Err(invalid("field already signed or locked"));
        }
        let root = base.root()?;
        let mut refs = array(self.form.dict_get(b"Fields"))?.to_vec();
        let mut names: BTreeSet<_> = self.fields.keys().cloned().collect();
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
        let place = placement(base, &plan.slot)?;
        for slot in &plan.reserve {
            allocate(slot, &placement(base, slot)?)?;
        }
        let id = if let Some((V::Ref(id, _), widget)) = self.fields.get(&plan.slot.name) {
            let page = base.page_ref(plan.slot.page)?;
            if widget.dict_get(b"P") != Some(&page)
                || !matches_rect(widget.dict_get(b"Rect"), &place.rect)
            {
                return Err(invalid(
                    "reserved widget does not match the approved page and rectangle",
                ));
            }
            builder.set_object(*id, widget.clone());
            *id
        } else {
            allocate(&plan.slot, &place)?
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
        let widget = builder.get_object_mut(id).unwrap();
        widget.dict_set(b"V", V::obj_ref(sig_id));
        widget.dict_set(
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
        let mut field = transform(b"FieldMDP");
        field.dict_set(b"Data", root);
        field.dict_set(
            b"TransformParams",
            params(vec![
                (b"Action".to_vec(), V::name(b"Include")),
                (b"Fields".to_vec(), list),
            ]),
        );
        transforms.push(field);
        Ok((id, place, V::Array(transforms)))
    }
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
