// SPDX-License-Identifier: MPL-2.0
//! Replay xref rows oldest first. Every changed definition, even an unreachable
//! one, must be accounted for by a permitted edit in that specific revision.
use super::{
    budget,
    dss::{EvidenceSet, Streams},
    history::{Entry, History, Index},
    invalid,
    locks::{array, name, named, same_widget_value},
    report::{Candidate, SignatureClaims},
    ChangeClassification as Change, DssEvidence, SignatureKind as Kind,
};
use crate::{
    security::{decode_pdf_string_bounded, BaseXrefInfo, XrefRevision, XrefRow},
    Limits, PdfVal as V, Result,
};
use std::collections::{HashMap, HashSet};

pub(super) struct Analysis {
    pub candidates: Vec<Candidate>,
    pub dss_history: Vec<(usize, DssEvidence)>,
    /// Fields that a signature has settled.
    pub locked: HashSet<String>,
    /// No further approval is permitted, or nothing is known about what is.
    pub sealed: bool,
}

struct Field {
    name: String,
    kind: Vec<u8>,
    flags: i64,
}

pub(super) struct Snapshot<'a> {
    rev: &'a XrefRevision,
    root: u32,
    objects: HashMap<u32, &'a Entry>,
    fields: HashMap<u32, Field>,
    cert: Option<u32>,
    evidence: EvidenceSet,
}

impl<'a> Snapshot<'a> {
    fn new(
        rev: &'a XrefRevision,
        rows: &HashMap<u32, XrefRow>,
        index: &'a Index,
        limits: Limits,
    ) -> Result<Self> {
        let mut objects = HashMap::new();
        for (&id, row) in rows {
            let key = match *row {
                XrefRow::Free(_) => continue,
                XrefRow::InUse { offset, .. } => (offset, 0),
                XrefRow::Compressed { stream, .. } => (
                    rows[&stream]
                        .offset()
                        .ok_or_else(|| invalid("missing ObjStm"))?,
                    id,
                ),
            };
            objects.insert(
                id,
                index
                    .objects
                    .get(&key)
                    .ok_or_else(|| invalid("missing historical object"))?,
            );
        }
        let root = rev.root.ok_or_else(|| invalid("missing root"))?.obj_number;
        let mut snap = Self {
            rev,
            root,
            objects,
            fields: HashMap::new(),
            cert: None,
            evidence: EvidenceSet::default(),
        };
        if snap.entry(root)?.stream.is_some()
            || !named(&snap.entry(root)?.value, b"Type", b"Catalog")
        {
            return Err(invalid("invalid catalog"));
        }
        if let Some(perms) = snap.catalog().dict_get(b"Perms") {
            let perms = snap.resolve(perms)?;
            snap.cert = Some(
                perms
                    .dict_get(b"DocMDP")
                    .and_then(V::as_ref_num)
                    .ok_or_else(|| invalid("unknown permissions"))?,
            );
            if perms.dict_entries().is_none_or(|d| d.len() != 1) {
                return Err(invalid("unknown permissions"));
            }
        }
        snap.fields = snap.read_fields(limits)?;
        if snap
            .cert
            .is_some_and(|id| !named(&snap.objects[&id].value, b"Type", b"Sig"))
        {
            return Err(invalid("missing certification signature"));
        }
        for (&id, field) in &snap.fields {
            if field.kind != b"Sig" {
                continue;
            }
            if let Some(v) = snap.objects[&id].value.dict_get(b"V") {
                let sig = snap.resolve(v)?;
                if !(matches!(v, V::Ref(..))
                    && (named(sig, b"Type", b"Sig")
                        || named(sig, b"Type", b"DocTimeStamp")
                        || sig.dict_get(b"ByteRange").is_some()))
                {
                    return Err(invalid("unrecognized signature value"));
                }
            }
        }
        Ok(snap)
    }

    pub fn entry(&self, id: u32) -> Result<&'a Entry> {
        self.objects
            .get(&id)
            .copied()
            .ok_or_else(|| invalid("missing live object"))
    }

    pub fn catalog(&self) -> &'a V {
        &self.objects[&self.root].value
    }

    pub fn resolve(&self, v: &'a V) -> Result<&'a V> {
        if let V::Ref(id, _) = v {
            let entry = self.entry(*id)?;
            if entry.stream.is_some() {
                return Err(invalid("unexpected stream in dictionary or array"));
            }
            Ok(&entry.value)
        } else {
            Ok(v)
        }
    }

    fn form(&self) -> Result<Option<&'a V>> {
        self.catalog()
            .dict_get(b"AcroForm")
            .map(|v| self.resolve(v))
            .transpose()
    }

    fn read_fields(&self, limits: Limits) -> Result<HashMap<u32, Field>> {
        let mut fields = HashMap::new();
        let mut names = HashSet::new();
        let Some(form) = self.form()? else {
            return Ok(fields);
        };
        if form.dict_get(b"XFA").is_some()
            || form.dict_get(b"NeedAppearances") == Some(&V::Bool(true))
        {
            return Err(invalid("dynamic forms cannot be verified"));
        }
        let Some(top) = form.dict_get(b"Fields") else {
            return Ok(fields);
        };
        let mut stack = vec![(
            self.resolve(top)?,
            String::new(),
            Vec::<u8>::new(),
            0,
            1usize,
        )];
        while let Some((items, parent, inherited, inherited_flags, depth)) = stack.pop() {
            if depth > limits.max_depth {
                return Err(budget("field depth"));
            }
            for item in array(Some(items))? {
                if fields.len() >= limits.max_objects.min(4096) {
                    return Err(budget("field count"));
                }
                let id = item
                    .as_ref_num()
                    .ok_or_else(|| invalid("indirect field required"))?;
                let field = self.resolve(item)?;
                let key = match field.dict_get(b"T") {
                    Some(t) if parent.is_empty() => name(t)?,
                    Some(t) => format!("{parent}.{}", name(t)?),
                    None if !parent.is_empty() && named(field, b"Subtype", b"Widget") => {
                        parent.clone()
                    }
                    _ => return Err(invalid("unnamed field")),
                };
                if key.len() > limits.max_string_bytes
                    || (field.dict_get(b"T").is_some() && !names.insert(key.clone()))
                {
                    return Err(invalid("ambiguous or oversized field name"));
                }
                let kind = match field.dict_get(b"FT") {
                    Some(V::Name(k)) if k.len() <= 128 => k.clone(),
                    None => inherited.clone(),
                    _ => return Err(invalid("invalid field type")),
                };
                let flags = match field.dict_get(b"Ff") {
                    Some(V::Int(flags)) => *flags,
                    None => inherited_flags,
                    _ => return Err(invalid("invalid field flags")),
                };
                if let Some(kids) = field.dict_get(b"Kids") {
                    stack.push((
                        self.resolve(kids)?,
                        key.clone(),
                        kind.clone(),
                        flags,
                        depth + 1,
                    ));
                }
                if fields
                    .insert(
                        id,
                        Field {
                            name: key,
                            kind,
                            flags,
                        },
                    )
                    .is_some()
                {
                    return Err(invalid("cyclic field tree"));
                }
            }
        }
        Ok(fields)
    }

    fn signing_field(&self, sig: u32) -> Result<Option<u32>> {
        let mut found = None;
        for (&id, field) in &self.fields {
            if field.kind == b"Sig"
                && self.objects[&id]
                    .value
                    .dict_get(b"V")
                    .and_then(V::as_ref_num)
                    == Some(sig)
                && found.replace(id).is_some()
            {
                return Err(invalid("ambiguous signing field"));
            }
        }
        Ok(found)
    }
}

#[derive(Default)]
struct Policy {
    frozen: bool,
    archival_only: bool,
    /// A certification with /P 3, which leaves comments open besides the forms.
    comments: bool,
    locked: HashSet<String>,
}

impl Policy {
    fn permits(&self, key: &str) -> bool {
        !self.frozen && !self.archival_only && !self.locked.contains(key)
    }

    fn accumulate(
        &mut self,
        snap: &Snapshot<'_>,
        sig: &V,
        field: Option<u32>,
        kind: Kind,
    ) -> Result<()> {
        let mut doc_mdp = false;
        let mut field_mdp = None;
        if let Some(reference) = sig.dict_get(b"Reference") {
            let transforms = array(Some(snap.resolve(reference)?))?;
            if transforms.len() > 2 {
                return Err(invalid("too many signature transforms"));
            }
            for transform in transforms {
                let transform = snap.resolve(transform)?;
                let params = snap.resolve(
                    transform
                        .dict_get(b"TransformParams")
                        .ok_or_else(|| invalid("missing transform parameters"))?,
                )?;
                if (params.dict_get(b"V").is_some() && !named(params, b"V", b"1.2"))
                    || transform
                        .dict_get(b"Data")
                        .is_some_and(|v| v.as_ref_num() != Some(snap.root))
                {
                    return Err(invalid("unsupported transform target or version"));
                }
                if named(transform, b"TransformMethod", b"DocMDP") && !doc_mdp {
                    doc_mdp = true;
                    match params.dict_get(b"P") {
                        Some(V::Int(1)) => self.archival_only = true,
                        Some(V::Int(2)) => {}
                        Some(V::Int(3)) => self.comments = true,
                        _ => return Err(invalid("unknown DocMDP permission")),
                    }
                } else if named(transform, b"TransformMethod", b"FieldMDP") && field_mdp.is_none() {
                    field_mdp = Some(params);
                } else {
                    return Err(invalid("unsupported or duplicate signature transform"));
                }
            }
        }
        if doc_mdp != (kind == Kind::Certification) {
            return Err(invalid("inconsistent certification"));
        }
        if let Some(id) = field {
            self.locked.insert(snap.fields[&id].name.clone());
            if let Some(lock) = snap.objects[&id].value.dict_get(b"Lock") {
                let lock = snap.resolve(lock)?;
                if field_mdp.is_none_or(|params| {
                    [b"Action".as_slice(), b"Fields"]
                        .iter()
                        .any(|k| lock.dict_get(k) != params.dict_get(k))
                }) {
                    return Err(invalid("inconsistent widget lock"));
                }
            }
        }
        let Some(params) = field_mdp else {
            return Ok(());
        };
        let all = named(params, b"Action", b"All");
        let exclude = named(params, b"Action", b"Exclude");
        if !all && !exclude && !named(params, b"Action", b"Include") {
            return Err(invalid("unsupported field lock"));
        }
        let mut selected = HashSet::new();
        if !all {
            let items = array(params.dict_get(b"Fields"))?;
            if items.len() > 4096 {
                return Err(budget("field locks"));
            }
            for item in items {
                selected.insert(name(item)?);
            }
        }
        for field in snap.fields.values() {
            let key = &field.name;
            let listed = selected.contains(key)
                || key
                    .match_indices('.')
                    .any(|(i, _)| selected.contains(&key[..i]));
            if all || listed != exclude {
                self.locked.insert(key.clone());
            }
        }
        Ok(())
    }
}

fn same_except(left: &V, right: &V, keys: &[&[u8]]) -> bool {
    let (Some(a), Some(b)) = (left.dict_entries(), right.dict_entries()) else {
        return false;
    };
    let mut entries = HashMap::new();
    for (k, v) in a {
        if !keys.contains(&k.as_slice()) {
            entries.insert(k.as_slice(), v);
        }
    }
    for (k, v) in b {
        if !keys.contains(&k.as_slice())
            && entries
                .remove(k.as_slice())
                .is_none_or(|prior| !same_widget_value(prior, v))
        {
            return false;
        }
    }
    entries.is_empty()
}

fn passive(v: &V) -> bool {
    match v {
        V::Dict(entries) => entries.iter().all(|(k, item)| {
            !matches!(
                k.as_slice(),
                b"A" | b"AA"
                    | b"OpenAction"
                    | b"Next"
                    | b"JS"
                    | b"JavaScript"
                    | b"Launch"
                    | b"RichMediaContent"
                    | b"Outlines"
                    | b"OC"
                    | b"XFA"
            ) && passive(item)
        }),
        V::Array(items) => items.iter().all(passive),
        _ => true,
    }
}

fn references(v: &V, out: &mut Vec<u32>) {
    match v {
        V::Ref(n, _) => out.push(*n),
        V::Dict(items) => {
            for (_, x) in items {
                references(x, out);
            }
        }
        V::Array(items) => {
            for x in items {
                references(x, out);
            }
        }
        _ => {}
    }
}

fn collect_array_non_field_refs(items: &[V], fields: &HashMap<u32, Field>, refs: &mut Vec<u32>) {
    for item in items {
        if !item.as_ref_num().is_some_and(|n| fields.contains_key(&n)) {
            references(item, refs);
        }
    }
}

fn collect_container_edge(
    value: &V,
    fields: &HashMap<u32, Field>,
    arrays: &mut HashSet<u32>,
    refs: &mut Vec<u32>,
) {
    if let Some(id) = value.as_ref_num() {
        arrays.insert(id);
    } else if let V::Array(items) = value {
        collect_array_non_field_refs(items, fields, refs);
    } else {
        references(value, refs);
    }
}

// A field or DSS dictionary cannot double as a page resource, appearance,
// action target, trailer /Info dictionary, or arbitrary object elsewhere in the signed graph.
fn protected(snap: &Snapshot<'_>) -> Result<HashSet<u32>> {
    let mut refs = Vec::new();
    if let Some(info) = snap.rev.info {
        refs.push(info.obj_number);
    }
    let mut arrays = HashSet::new();
    let form = snap.form()?;
    let form_id = snap.catalog().dict_get(b"AcroForm").and_then(V::as_ref_num);
    // Defer array objects until all legitimate ownership edges are known.
    for (&id, entry) in &snap.objects {
        let value = &entry.value;
        if snap.evidence.containers.contains_key(&id) || matches!(value, V::Array(_)) {
            continue;
        }
        let Some(entries) = value.dict_entries() else {
            references(value, &mut refs);
            continue;
        };
        let page = named(value, b"Type", b"Page");
        for (k, v) in entries {
            if id == snap.root && k == b"DSS" {
                continue;
            }
            if id == snap.root && k == b"AcroForm" {
                if let Some(entries) = v.dict_entries() {
                    for (key, item) in entries {
                        if key == b"Fields" {
                            collect_container_edge(item, &snap.fields, &mut arrays, &mut refs);
                        } else {
                            references(item, &mut refs);
                        }
                    }
                }
                continue;
            }
            if (form.is_some_and(|f| std::ptr::eq(f, value)) && k == b"Fields")
                || (snap.fields.contains_key(&id) && k == b"Kids")
                || (page && k == b"Annots")
            {
                collect_container_edge(v, &snap.fields, &mut arrays, &mut refs);
            } else if snap.fields.contains_key(&id)
                && k == b"Parent"
                && v.as_ref_num().is_some_and(|n| snap.fields.contains_key(&n))
            {
                // A widget that is apart from its field points back to it.
            } else {
                references(v, &mut refs);
            }
        }
    }
    for (&id, entry) in &snap.objects {
        if let V::Array(items) = &entry.value {
            if arrays.contains(&id) {
                // Only the actual field references are normal edges. Protect
                // aliases inside direct annotations and mixed-use DSS arrays.
                if snap.evidence.containers.contains_key(&id) {
                    refs.push(id);
                }
                collect_array_non_field_refs(items, &snap.fields, &mut refs);
            } else if !snap.evidence.containers.contains_key(&id) {
                references(&entry.value, &mut refs);
            }
        }
    }
    // An outside edge to a normal container protects its contents too.
    let mut protected = HashSet::new();
    while let Some(id) = refs.pop() {
        if protected.insert(id)
            && (Some(id) == form_id
                || arrays.contains(&id)
                || snap.evidence.containers.contains_key(&id))
        {
            references(&snap.entry(id)?.value, &mut refs);
        }
    }
    Ok(protected)
}

// Admit only fresh, passive appearance resources. An alias to an old stream
// would otherwise allow a widget edit to replace shared page graphics.
fn fresh_graph(
    old: &Snapshot<'_>,
    new: &Snapshot<'_>,
    root: &V,
    allowed: &mut HashSet<u32>,
) -> Result<()> {
    let mut pending = Vec::new();
    references(root, &mut pending);
    let mut seen = HashSet::new();
    while let Some(id) = pending.pop() {
        if !seen.insert(id) {
            continue;
        }
        let v = &new.entry(id)?.value;
        // Text may use a font that was there, as long as nobody touches it.
        if named(v, b"Type", b"Font")
            && old
                .objects
                .get(&id)
                .is_some_and(|prior| std::ptr::eq(*prior, new.objects[&id]))
        {
            continue;
        }
        if id < old.rev.size
            || !passive(v)
            || named(v, b"Type", b"Page")
            || named(v, b"Type", b"Catalog")
            || v.dict_get(b"ByteRange").is_some()
        {
            return Err(invalid("non-isolated resource"));
        }
        allowed.insert(id);
        references(v, &mut pending);
    }
    Ok(())
}

/// One picture, which is a form of its own.
fn picture(new: &Snapshot<'_>, value: &V) -> Result<()> {
    let id = value
        .as_ref_num()
        .ok_or_else(|| invalid("indirect appearance required"))?;
    let xobject = new.entry(id)?;
    if xobject.stream.is_none() || !named(&xobject.value, b"Subtype", b"Form") {
        return Err(invalid("unsupported appearance"));
    }
    Ok(())
}

/// Accepts a new appearance on a widget that is signed or filled in. What the author drew may
/// give way to it, but neither may it vanish nor its objects change. With `states`, there can
/// be a picture for each state of a button.
fn fresh_appearance(
    old: &Snapshot<'_>,
    new: &Snapshot<'_>,
    before: &V,
    after: &V,
    states: bool,
    allowed: &mut HashSet<u32>,
) -> Result<()> {
    let Some(ap) = after.dict_get(b"AP") else {
        return if before.dict_get(b"AP").is_none() {
            Ok(())
        } else {
            Err(invalid("appearance removed"))
        };
    };
    if before
        .dict_get(b"AP")
        .is_some_and(|prior| same_widget_value(prior, ap))
    {
        return Ok(());
    }
    let normal = ap
        .dict_get(b"N")
        .ok_or_else(|| invalid("missing normal appearance"))?;
    if states {
        for (key, value) in ap.dict_entries().unwrap_or_default() {
            if !matches!(key.as_slice(), b"N" | b"D" | b"R") {
                return Err(invalid("unsupported appearance"));
            }
            match value.dict_entries() {
                Some(looks) => {
                    for (_, look) in looks {
                        picture(new, look)?;
                    }
                }
                None => picture(new, value)?,
            }
        }
    } else {
        if ap.dict_entries().is_none_or(|d| d.len() != 1) {
            return Err(invalid("unsupported appearance"));
        }
        picture(new, normal)?;
    }
    fresh_graph(old, new, ap, allowed)
}

/// Whether this is the widget of the field that `sig` signs, apart from the field itself.
fn separate_widget(old: &Snapshot<'_>, new: &Snapshot<'_>, id: u32, sig: u32) -> Result<bool> {
    let widget = &old.entry(id)?.value;
    let Some(parent) = widget.dict_get(b"Parent").and_then(V::as_ref_num) else {
        return Ok(false);
    };
    let field = &old.entry(parent)?.value;
    let Some(kids) = field.dict_get(b"Kids") else {
        return Ok(false);
    };
    let kids = array(Some(old.resolve(kids)?))?;
    let signed = &new.entry(parent)?.value;
    Ok(kids.len() == 1
        && kids[0].as_ref_num() == Some(id)
        && named(widget, b"Subtype", b"Widget")
        && widget.dict_get(b"T").is_none()
        && widget.dict_get(b"V").is_none()
        && field.dict_get(b"V").is_none()
        && signed.dict_get(b"V").and_then(V::as_ref_num) == Some(sig)
        && old
            .fields
            .get(&parent)
            .is_some_and(|f| f.name == old.fields[&id].name))
}

fn field_edit(
    old: &Snapshot<'_>,
    new: &Snapshot<'_>,
    id: u32,
    signature: Option<(u32, Kind)>,
    allowed: &mut HashSet<u32>,
) -> Result<bool> {
    let before = &old.entry(id)?.value;
    let after = &new.entry(id)?.value;
    let field = &old.fields[&id];
    if new.entry(id)?.stream.is_some() || !passive(after) || field.flags & 1 != 0 {
        return Err(invalid("active or read-only field"));
    }
    if let Some((sig, Kind::Approval)) = signature.filter(|_| field.kind == b"Sig") {
        if separate_widget(old, new, id, sig)? {
            if !same_except(before, after, &[b"AP"]) {
                return Err(invalid("signature widget changed"));
            }
            fresh_appearance(old, new, before, after, false, allowed)?;
            return Ok(false);
        }
    }
    if field.kind != b"Sig" {
        filled(old, new, id, allowed)?;
        Ok(false)
    } else {
        let value = after
            .dict_get(b"V")
            .ok_or_else(|| invalid("missing form value"))?;
        let (sig, kind) = signature.ok_or_else(|| invalid("missing new signature"))?;
        if value.as_ref_num() != Some(sig)
            || before.dict_get(b"V").is_some()
            || before.dict_get(b"SV").is_some()
            || (kind == Kind::DocTimeStamp
                && (before.dict_get(b"AP").is_some() || after.dict_get(b"AP").is_some()))
            || !same_except(before, after, &[b"V", b"AP", b"Lock"])
            || before
                .dict_get(b"Lock")
                .is_some_and(|lock| Some(lock) != after.dict_get(b"Lock"))
        {
            return Err(invalid("signature slot changed"));
        }
        fresh_appearance(old, new, before, after, false, allowed)?;
        allowed.insert(sig);
        Ok(kind == Kind::DocTimeStamp)
    }
}

/// Accepts a new value in a field, with the picture that shows it. A widget can be apart from
/// the field that has the value.
fn filled(
    old: &Snapshot<'_>,
    new: &Snapshot<'_>,
    id: u32,
    allowed: &mut HashSet<u32>,
) -> Result<()> {
    const PUSH_BUTTON: i64 = 1 << 16;
    let before = &old.entry(id)?.value;
    let after = &new.entry(id)?.value;
    let field = &old.fields[&id];
    let value = after.dict_get(b"V");
    let changed = value != before.dict_get(b"V");
    let (fits, states, keys): (bool, bool, &[&[u8]]) = match field.kind.as_slice() {
        kind @ (b"Tx" | b"Ch") => {
            let fits = match value {
                Some(V::Str(_)) => changed,
                Some(V::Array(items)) => {
                    changed && kind == b"Ch" && items.iter().all(|v| matches!(v, V::Str(_)))
                }
                // Only the picture is new, so the value has to be new in the field above.
                None => !changed && value_changed_above(old, new, id)?,
                _ => false,
            };
            (fits, false, &[b"V", b"AP"])
        }
        b"Btn" => {
            let state = after.dict_get(b"AS");
            let switched = state != before.dict_get(b"AS");
            // A look that its field does not say is no value.
            let fits = field.flags & PUSH_BUTTON == 0
                && (!switched || matches!(state, Some(V::Name(_))))
                && match value {
                    Some(V::Name(_)) => changed,
                    None => !changed && value_changed_above(old, new, id)?,
                    _ => false,
                };
            (fits, true, &[b"V", b"AS", b"AP"])
        }
        _ => (false, false, &[]),
    };
    if !fits || !same_except(before, after, keys) {
        return Err(invalid("unsupported field modification"));
    }
    fresh_appearance(old, new, before, after, states, allowed)
}

/// Whether this widget belongs to a field above it whose value changes now.
fn value_changed_above(old: &Snapshot<'_>, new: &Snapshot<'_>, id: u32) -> Result<bool> {
    let widget = &old.entry(id)?.value;
    let above = widget.dict_get(b"Parent").and_then(V::as_ref_num);
    let Some(above) = above.filter(|n| {
        widget.dict_get(b"T").is_none()
            && old
                .fields
                .get(n)
                .is_some_and(|f| f.name == old.fields[&id].name)
    }) else {
        return Ok(false);
    };
    Ok(old.entry(above)?.value.dict_get(b"V") != new.entry(above)?.value.dict_get(b"V"))
}

/// The kinds of annotations that are comments. Links, fields, files and media are not.
const COMMENTS: [&[u8]; 15] = [
    b"Text",
    b"FreeText",
    b"Line",
    b"Square",
    b"Circle",
    b"Polygon",
    b"PolyLine",
    b"Highlight",
    b"Underline",
    b"Squiggly",
    b"StrikeOut",
    b"Stamp",
    b"Caret",
    b"Ink",
    b"Popup",
];

/// The annotations of a page, and the object of their list if it has one of its own.
fn annotations<'a>(snap: &Snapshot<'a>, page: &'a V) -> Result<(Option<u32>, &'a [V])> {
    let Some(list) = page.dict_get(b"Annots") else {
        return Ok((None, &[]));
    };
    Ok((list.as_ref_num(), array(Some(snap.resolve(list)?))?))
}

/// The comment behind an entry in the list of a page. Everything else is `None`.
fn comment<'a>(snap: &Snapshot<'a>, item: &'a V) -> Result<Option<&'a V>> {
    let value = match item.as_ref_num() {
        Some(id) if snap.fields.contains_key(&id) || snap.entry(id)?.stream.is_some() => {
            return Ok(None)
        }
        Some(id) => &snap.entry(id)?.value,
        None => item,
    };
    let known = matches!(value.dict_get(b"Subtype"), Some(V::Name(kind))
        if COMMENTS.contains(&kind.as_slice()));
    Ok(known.then_some(value))
}

/// References from anywhere but the lists of pages, other comments and the structure tree.
fn outside_references(v: &V, out: &mut Vec<u32>) {
    match v {
        V::Dict(entries) => {
            let link = named(v, b"Type", b"OBJR");
            for (key, item) in entries {
                if !(link && key == b"Obj") {
                    outside_references(item, out);
                }
            }
        }
        V::Array(items) => {
            for item in items {
                outside_references(item, out);
            }
        }
        _ => references(v, out),
    }
}

/// Accepts comments that were added, changed or taken off a page. Whatever else is on the page
/// stays there in the same order, and nothing of the author's becomes a part of a comment.
fn comment_edits(
    old: &Snapshot<'_>,
    new: &Snapshot<'_>,
    protected: &HashSet<u32>,
    allowed: &mut HashSet<u32>,
) -> Result<bool> {
    let touched = |id: u32| -> Result<bool> { Ok(!std::ptr::eq(old.entry(id)?, new.entry(id)?)) };
    let pages: Vec<u32> = old
        .objects
        .iter()
        .filter(|(_, entry)| named(&entry.value, b"Type", b"Page"))
        .map(|(&id, _)| id)
        .collect();
    let mut lists = HashSet::<u32>::new();
    let mut known = HashSet::<u32>::new();
    let mut edits = Vec::new();
    for &page in &pages {
        let (before, after) = (&old.entry(page)?.value, &new.entry(page)?.value);
        let (list, was) = annotations(old, before)?;
        lists.extend(list);
        for item in was {
            if comment(old, item)?.is_some() {
                known.extend(item.as_ref_num());
            }
        }
        let mut edited = touched(page)?;
        if let Some(id) = list {
            edited |= touched(id)?;
        }
        for id in was.iter().filter_map(V::as_ref_num) {
            edited |= touched(id)?;
        }
        if edited {
            edits.push((page, before, after, was));
        }
    }
    if edits.is_empty() {
        return Ok(false);
    }
    // A comment that is used in another way as well is more than a comment.
    let mut elsewhere = Vec::new();
    for (id, entry) in &old.objects {
        if known.contains(id) || lists.contains(id) {
            continue;
        }
        match entry.value.dict_entries() {
            Some(entries) if named(&entry.value, b"Type", b"Page") => {
                for (_, item) in entries.iter().filter(|(key, _)| key != b"Annots") {
                    outside_references(item, &mut elsewhere);
                }
            }
            _ => outside_references(&entry.value, &mut elsewhere),
        }
    }
    let elsewhere: HashSet<u32> = elsewhere.into_iter().collect();

    let mut changed = false;
    for (page, before, after, was) in edits {
        if touched(page)? {
            if new.entry(page)?.stream.is_some() || !same_except(before, after, &[b"Annots"]) {
                return Err(invalid("page changed"));
            }
            allowed.insert(page);
            changed = true;
        }
        let (list, now) = annotations(new, after)?;
        if let Some(id) = list {
            let same = before.dict_get(b"Annots") == after.dict_get(b"Annots");
            if id < old.rev.size && !same {
                return Err(invalid("reused annotation list"));
            }
            if id >= old.rev.size || touched(id)? {
                if protected.contains(&id) {
                    return Err(invalid("shared annotation list"));
                }
                allowed.insert(id);
                changed = true;
            }
        }
        // Fields, links and all that is not a comment.
        let mut fixed = Vec::new();
        for item in was {
            if comment(old, item)?.is_none() {
                fixed.push(item);
            }
        }
        let mut kept = Vec::new();
        let mut comments = HashSet::<u32>::new();
        for item in now {
            if comment(new, item)?.is_none() {
                kept.push(item);
            } else {
                comments.extend(item.as_ref_num());
            }
        }
        if fixed != kept {
            return Err(invalid("annotation is not a comment"));
        }
        for item in now {
            let Some(value) = comment(new, item)? else {
                continue;
            };
            let prior = if let Some(id) = item.as_ref_num() {
                if was.contains(item) {
                    if !touched(id)? {
                        continue;
                    }
                    if elsewhere.contains(&id) {
                        return Err(invalid("shared comment"));
                    }
                    Some(&old.entry(id)?.value)
                } else if id < old.rev.size {
                    return Err(invalid("reused object as a comment"));
                } else {
                    None
                }
            } else if was.contains(item) {
                continue;
            } else {
                None
            };
            fresh_comment(old, new, page, &comments, prior, value, allowed)?;
            allowed.extend(item.as_ref_num());
            changed = true;
        }
    }
    Ok(changed)
}

/// Accepts one comment. What it shows is new or was there before, and it can do nothing.
fn fresh_comment(
    old: &Snapshot<'_>,
    new: &Snapshot<'_>,
    page: u32,
    comments: &HashSet<u32>,
    prior: Option<&V>,
    value: &V,
    allowed: &mut HashSet<u32>,
) -> Result<()> {
    if !passive(value)
        || value.dict_get(b"ByteRange").is_some()
        || prior.is_some_and(|p| p.dict_get(b"Subtype") != value.dict_get(b"Subtype"))
    {
        return Err(invalid("active comment"));
    }
    for (key, item) in value.dict_entries().unwrap_or_default() {
        if prior
            .and_then(|p| p.dict_get(key))
            .is_some_and(|before| same_widget_value(before, item))
        {
            continue;
        }
        match key.as_slice() {
            b"P" if item.as_ref_num() == Some(page) => {}
            b"Popup" | b"Parent" | b"IRT"
                if item.as_ref_num().is_some_and(|id| comments.contains(&id)) => {}
            b"P" | b"Popup" | b"Parent" | b"IRT" => {
                return Err(invalid("comment points elsewhere"));
            }
            _ => fresh_graph(old, new, item, allowed)?,
        }
    }
    Ok(())
}

// A timestamp may append an invisible signature field. No page annotation,
// appearance or unrelated form property may be introduced by this exception.
fn timestamp_field(
    old: &Snapshot<'_>,
    new: &Snapshot<'_>,
    sig: u32,
    allowed: &mut HashSet<u32>,
) -> Result<bool> {
    let Some(field) = new.signing_field(sig)? else {
        return Ok(false);
    };
    if old.fields.contains_key(&field) {
        return Ok(false);
    }
    let widget = &new.entry(field)?.value;
    if field < old.rev.size
        || !passive(widget)
        || !named(widget, b"FT", b"Sig")
        || widget.dict_entries().is_none_or(|d| {
            d.iter().any(|(k, _)| {
                !matches!(
                    k.as_slice(),
                    b"Type" | b"Subtype" | b"FT" | b"T" | b"V" | b"F" | b"Rect"
                )
            })
        })
        || widget.dict_get(b"Rect").is_some_and(
            |v| !matches!(v,V::Array(a) if a.len()==4 && a.iter().all(|n|n.as_f64()==Some(0.0))),
        )
    {
        return Err(invalid("visible or active timestamp field"));
    }
    let form = new
        .form()?
        .ok_or_else(|| invalid("missing timestamp form"))?;
    let prior = old.form()?;
    let fields = array(form.dict_get(b"Fields"))?;
    let before: &[V] = match prior {
        Some(f) if same_except(f, form, &[b"Fields"]) => array(f.dict_get(b"Fields"))?,
        None if form.dict_entries().is_some_and(|d| {
            d.iter()
                .all(|(k, _)| matches!(k.as_slice(), b"Fields" | b"SigFlags"))
        }) =>
        {
            &[]
        }
        _ => return Err(invalid("timestamp altered AcroForm")),
    };
    if fields.len() != before.len() + 1
        || !fields.starts_with(before)
        || fields.last().and_then(V::as_ref_num) != Some(field)
    {
        return Err(invalid("timestamp replaced existing fields"));
    }
    allowed.insert(field);
    if let Some(id) = new.catalog().dict_get(b"AcroForm").and_then(V::as_ref_num) {
        if id < old.rev.size
            && old.catalog().dict_get(b"AcroForm").and_then(V::as_ref_num) != Some(id)
        {
            return Err(invalid("reused timestamp form"));
        }
        allowed.insert(id);
    }
    Ok(true)
}

fn compare(
    old: &Snapshot<'_>,
    new: &Snapshot<'_>,
    policy: &Policy,
    signature: Option<(u32, Kind)>,
) -> Result<Change> {
    if old.rev.root != new.rev.root
        || old.rev.info != new.rev.info
        || old.cert != new.cert
        || old.objects.keys().any(|id| !new.objects.contains_key(id))
        || !new.evidence.retains(&old.evidence)
        || (old.catalog().dict_get(b"DSS").is_some() && new.catalog().dict_get(b"DSS").is_none())
    {
        return Err(invalid("removed or redirected signed objects"));
    }
    let mut allowed = HashSet::new();
    let mut evidence = false;
    let mut form = false;
    let protected = protected(old)?;
    if new
        .rev
        .changes
        .iter()
        .any(|&(id, row)| id != 0 && matches!(row, XrefRow::Free(_)))
    {
        return Err(invalid("free object transition after signing"));
    }
    let mut appended = false;
    if let Some((sig, kind)) = signature {
        if sig < old.rev.size || !passive(&new.entry(sig)?.value) {
            return Err(invalid("reused or active signature"));
        }
        match kind {
            Kind::DocTimeStamp => {
                evidence = true;
                allowed.insert(sig);
                appended = timestamp_field(old, new, sig, &mut allowed)?;
                if appended && allowed.iter().any(|id| protected.contains(id)) {
                    return Err(invalid("shared timestamp form"));
                }
            }
            Kind::Certification => return Err(invalid("late certification")),
            Kind::Approval => {}
        }
    }
    let catalog_keys: &[&[u8]] = if appended {
        &[b"DSS", b"AcroForm"]
    } else {
        &[b"DSS"]
    };
    if !same_except(old.catalog(), new.catalog(), catalog_keys) {
        return Err(invalid("catalog changed"));
    }
    let old_dss = old.catalog().dict_get(b"DSS");
    let new_dss = new.catalog().dict_get(b"DSS");
    if let Some(root) = new_dss {
        let dict = new.resolve(root)?;
        if !passive(dict) {
            return Err(invalid("active DSS"));
        }
        evidence |= new_dss != old_dss;
        for (&id, role) in &new.evidence.containers {
            if id < old.rev.size {
                if old.evidence.containers.get(&id) != Some(role) {
                    return Err(invalid("repurposed DSS container"));
                }
                if std::ptr::eq(old.entry(id)?, new.entry(id)?) {
                    continue;
                }
                if protected.contains(&id) {
                    return Err(invalid("shared DSS container"));
                }
            }
            allowed.insert(id);
            evidence = true;
        }
        for &id in &new.evidence.streams {
            if id >= old.rev.size {
                if !passive(&new.entry(id)?.value) {
                    return Err(invalid("active DSS stream"));
                }
                allowed.insert(id);
                evidence = true;
            } else if !old.evidence.streams.contains(&id)
                || !std::ptr::eq(old.entry(id)?, new.entry(id)?)
            {
                return Err(invalid("reused or modified DSS stream"));
            }
        }
    }
    if evidence {
        allowed.insert(new.root);
    }
    for (&id, field) in &old.fields {
        if std::ptr::eq(old.entry(id)?, new.entry(id)?) {
            continue;
        }
        if !policy.permits(&field.name) || protected.contains(&id) {
            return Err(invalid("locked or shared field"));
        }
        let stamp = field_edit(old, new, id, signature, &mut allowed)?;
        form |= !stamp;
        allowed.insert(id);
    }
    if policy.comments && !policy.frozen && !policy.archival_only {
        form |= comment_edits(old, new, &protected, &mut allowed)?;
    }
    if form && evidence {
        return Err(invalid(
            "form edits must be isolated from validation updates",
        ));
    }
    if policy.frozen && (form || evidence) {
        return Err(invalid("DocMDP forbids edits"));
    }
    let xref = new.rev.changes.iter().find_map(|&(id, row)| {
        (row.offset() == Some(new.rev.offset) && id >= old.rev.size).then_some(id)
    });
    for (&id, entry) in &new.objects {
        if old
            .objects
            .get(&id)
            .is_some_and(|prior| std::ptr::eq(*prior, *entry))
        {
            continue;
        }
        if Some(id) != xref && !allowed.contains(&id) {
            return Err(invalid("unaccounted object changed"));
        }
    }
    Ok(if form {
        Change::AllowedFormOrSignature
    } else if evidence {
        Change::AllowedDssOrTimestamp
    } else {
        Change::NoChanges
    })
}

/// What a signature dictionary says about itself.
fn claims(snap: &Snapshot<'_>, sig: &V, limits: Limits) -> SignatureClaims {
    let value = |key: &[u8]| {
        // The snapshot outlives the dictionary only when the value is indirect.
        match sig.dict_get(key)? {
            V::Ref(id, _) => Some(snap.entry(*id).ok()?.value.clone()),
            v => Some(v.clone()),
        }
    };
    let text = |key: &[u8]| match value(key)? {
        V::Str(raw) => {
            let text = decode_pdf_string_bounded(&raw, limits.max_string_bytes.min(4096));
            let text: String = text.chars().filter(|c| !c.is_control()).collect();
            (!text.trim().is_empty()).then_some(text)
        }
        _ => None,
    };
    SignatureClaims {
        sub_filter: match value(b"SubFilter") {
            Some(V::Name(n)) if n.len() <= 128 => Some(String::from_utf8_lossy(&n).into_owned()),
            _ => None,
        },
        name: text(b"Name"),
        reason: text(b"Reason"),
        location: text(b"Location"),
        time: text(b"M"),
    }
}

fn signature_in(
    rev: &XrefRevision,
    history: &History,
    seen: &mut HashSet<usize>,
) -> Result<Option<(u32, usize)>> {
    let mut found = None;
    for &(id, row) in &rev.changes {
        let Some(off) = row
            .offset()
            .filter(|off| history.signatures.contains_key(off) && seen.insert(*off))
        else {
            continue;
        };
        if found.replace((id, off)).is_some() {
            return Err(invalid("multiple signature gaps in one revision"));
        }
    }
    Ok(found)
}

pub(super) fn analyze(
    bytes: &[u8],
    info: &BaseXrefInfo,
    history: &History,
    index: &Index,
    limits: Limits,
) -> Result<Analysis> {
    let mut rows = HashMap::new();
    let mut seen = HashSet::new();
    let mut previous: Option<Snapshot<'_>> = None;
    let mut policy = Policy::default();
    let mut candidates: Vec<Candidate> = Vec::new();
    let mut streams = Streams::new(bytes, limits, index);
    let mut dss_history = Vec::new();
    for (revision, rev) in info.revisions.iter().rev().enumerate() {
        rows.extend(rev.changes.iter().copied());
        let mut current = Snapshot::new(rev, &rows, index, limits)?;
        current.evidence = streams.inspect(revision, &current, &mut dss_history)?;
        let signature = signature_in(rev, history, &mut seen)?.map(|(id, off)| {
            let v = &current.objects[&id].value;
            let kind = if named(v, b"Type", b"DocTimeStamp") {
                Kind::DocTimeStamp
            } else if current.cert == Some(id) {
                Kind::Certification
            } else {
                Kind::Approval
            };
            (id, off, kind)
        });
        if let Some(old) = previous.as_ref().filter(|_| !candidates.is_empty()) {
            let change = compare(
                old,
                &current,
                &policy,
                signature.map(|(id, _, kind)| (id, kind)),
            )
            .unwrap_or_else(|error| Change::DisallowedModification(error.to_string()));
            for candidate in &mut candidates {
                candidate.changes.merge(&change);
            }
        }
        if let Some((id, off, kind)) = signature {
            let entry = current.entry(id)?;
            let sig = &entry.value;
            let field = current.signing_field(id)?;
            let field_name = field
                .filter(|_| kind != Kind::DocTimeStamp)
                .map(|id| current.fields[&id].name.clone());
            let supported = match kind {
                Kind::DocTimeStamp => named(sig, b"SubFilter", b"ETSI.RFC3161"),
                _ => {
                    named(sig, b"Type", b"Sig")
                        && (named(sig, b"SubFilter", b"ETSI.CAdES.detached")
                            || named(sig, b"SubFilter", b"adbe.pkcs7.detached"))
                }
            };
            let in_field = field.is_some();
            let mut changes = Change::NoChanges;
            if (kind == Kind::Certification && !candidates.is_empty())
                || (kind == Kind::Approval && field.is_none())
                || (kind == Kind::DocTimeStamp && sig.dict_get(b"Reference").is_some())
                || policy.accumulate(&current, sig, field, kind).is_err()
            {
                policy.frozen = true;
                changes =
                    Change::Unverifiable("unknown or inconsistent signature permissions".into());
                for candidate in &mut candidates {
                    candidate.changes.merge(&changes);
                }
            }
            candidates.push(Candidate {
                legacy: named(sig, b"SubFilter", b"adbe.pkcs7.sha1"),
                revision,
                token: entry.token.clone(),
                gap: history.signatures[&off].clone(),
                end: if rev.offset == info.startxref_offset {
                    bytes.len()..=bytes.len()
                } else {
                    history.ends[&rev.offset].clone()
                },
                kind,
                in_field,
                field_name,
                claims: claims(&current, sig, limits),
                changes,
                supported,
            });
        }
        previous = Some(current);
    }
    streams.finish(index, info)?;
    Ok(Analysis {
        candidates,
        dss_history,
        sealed: policy.frozen || policy.archival_only,
        locked: policy.locked,
    })
}
