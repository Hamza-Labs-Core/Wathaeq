// SPDX-License-Identifier: MPL-2.0
//! Acrobat data files. Only field names and values cross the document boundary.
//! In particular a file specification, action, appearance or script is never used.
use super::*;
use crate::marks::exchange::{escape, hex};
use hayro_syntax::reader::{Reader as PdfReader, ReaderContext, ReaderExt};
use std::collections::HashSet;
use std::fmt::Write;

pub const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_DEPTH: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Xfdf,
    Fdf,
    /// One record with field names as the header, for spreadsheets. Export only.
    Csv,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Rejection {
    Unknown,
    Ambiguous,
    Type,
    Choice,
    /// Several buttons of the group have these words, and nothing says which one is meant.
    SameWords,
    Field(FieldProblem),
}

/// Names are for the person doing the import. Never put them in tracing events.
#[derive(Default)]
pub struct Report {
    pub changed: usize,
    pub rejected: Vec<(String, Rejection)>,
}

fn invalid() -> Error {
    Error::InvalidPdf("invalid, unsupported or oversized form data".into())
}

fn option(field: &RawField, i: usize) -> String {
    match &field.options[i].0 {
        PdfVal::Str(bytes) => decode_pdf_string_bounded(bytes, bytes.len()),
        _ => field.options[i].1.clone(),
    }
}

/// Whether a button of the group stands for these words.
fn has_words(field: &RawField, words: &str) -> bool {
    field.widgets.iter().any(|w| w.option() == words)
}

/// Whether the data says that no button is on. The state `Off` always does. The word does unless
/// it is that of a button. In such a group a value without words means it, unless a button has
/// none either. A button field without any value always means it.
fn is_off(field: &RawField, data: &Data) -> bool {
    match data {
        Data::State(name) => name == b"Off",
        Data::Text(values) => match values.as_slice() {
            [one] if one == "Off" => !has_words(field, "Off"),
            [one] if one.is_empty() => has_words(field, "Off") && !has_words(field, ""),
            _ => false,
        },
        Data::NoValue => matches!(field.kind, FieldKind::CheckBox | FieldKind::Radio),
        _ => false,
    }
}

fn values(field: &RawField, value: &FieldValue) -> Result<Vec<String>> {
    Ok(match value {
        FieldValue::Text(text) => vec![field
            .options
            .iter()
            .position(|(_, shown)| shown == text)
            .map_or_else(|| text.clone(), |i| option(field, i))],
        FieldValue::On(on) => vec![match on.and_then(|i| field.widgets.get(i)) {
            None if has_words(field, "Off") => String::new(),
            None => "Off".into(),
            Some(RawWidget {
                export: Some(text), ..
            }) => text.clone(),
            Some(w) => std::str::from_utf8(&w.on)
                .map_err(|_| invalid())?
                .to_owned(),
        }],
        FieldValue::Items(indices) => indices.iter().map(|&i| option(field, i)).collect(),
    })
}

fn xml_text(text: &str) -> Result<String> {
    if text.chars().any(|c| {
        (c < ' ' && !matches!(c, '\r' | '\n' | '\t')) || matches!(c, '\u{fffe}' | '\u{ffff}')
    }) {
        return Err(invalid());
    }
    Ok(escape(text).replace('\r', "&#13;"))
}

// Quoting keeps separators and line breaks inside the cell. An apostrophe keeps
// spreadsheet applications from evaluating a field name or answer as a formula.
fn csv_cell(line: &mut String, text: &str, first: bool) {
    if !first {
        line.push(',');
    }
    line.push('"');
    if text.trim_start().starts_with(['=', '+', '-', '@']) || text.starts_with(['\t', '\n', '\r']) {
        line.push('\'');
    }
    line.push_str(&text.replace('"', "\"\""));
    line.push('"');
}

// Source PDFs can still contain pages removed from the current document.
fn active_widgets(edit: &EditSession) -> Result<HashSet<(usize, usize)>> {
    let mut pages = HashSet::new();
    for i in 0..edit.current.pages.len() {
        if let Some(target) = edit.mark_target(i)? {
            pages.insert(target);
        }
    }
    Ok(pages)
}

/// Export stored values, including edits that have not yet been saved. Never export passwords,
/// file-selection fields, anonymous widgets, or fields marked NoExport.
pub fn export(edit: &EditSession, format: Format) -> Result<Vec<u8>> {
    if !edit.may_copy() {
        return Err(invalid());
    }
    let mut record = String::new();
    let mut out = String::from(match format {
        Format::Csv => "\u{feff}",
        Format::Fdf => "%FDF-1.2\n1 0 obj\n<< /FDF << /Fields [\n",
        Format::Xfdf => {
            r#"<?xml version="1.0" encoding="UTF-8"?><xfdf xmlns="http://ns.adobe.com/xfdf/" xml:space="preserve"><fields>"#
        }
    });
    let mut seen = HashSet::new();
    let pages = active_widgets(edit)?;
    for source in edit.active_source_indices() {
        let doc = edit.form_source(source)?;
        for (i, f) in read_form(&doc).into_iter().enumerate() {
            if !f.widgets.iter().any(|w| pages.contains(&(source, w.page)))
                || f.name.starts_with('\0')
                || f.flags & 4 != 0
                || f.kind == FieldKind::Text && f.flags & (PASSWORD | FILE) != 0
            {
                continue;
            }
            if !seen.insert(f.name.clone()) {
                return Err(invalid());
            }
            let current = edit
                .current
                .marks
                .entries
                .values
                .get(&(source, i))
                .unwrap_or(&f.value);
            let data = values(&f, current)?;
            match format {
                Format::Csv => {
                    // A cell cannot tell a button without words from no button at all.
                    if matches!(f.kind, FieldKind::CheckBox | FieldKind::Radio)
                        && has_words(&f, "Off")
                        && has_words(&f, "")
                    {
                        return Err(invalid());
                    }
                    csv_cell(&mut out, &f.name, seen.len() == 1);
                    csv_cell(&mut record, &data.join("\n"), seen.len() == 1);
                }
                Format::Fdf => {
                    write!(out, "<< /T {} /V ", hex(&f.name)).unwrap();
                    match current {
                        FieldValue::On(on) => {
                            let button = on.and_then(|i| f.widgets.get(i));
                            // The words of an option are text, the state of a button is a name.
                            // Words that another button has too would not say which one it is.
                            let clear = |w: &RawWidget| {
                                let same = |o: &RawWidget| o.on == w.on || o.export != w.export;
                                w.export.is_some() && f.widgets.iter().all(same)
                            };
                            if button.is_some_and(clear) {
                                out.push_str(&hex(&data[0]));
                            } else {
                                let mut encoded = vec![b'/'];
                                name_token(
                                    &mut encoded,
                                    button.map_or(b"Off".as_slice(), |w| w.on.as_slice()),
                                );
                                out.push_str(std::str::from_utf8(&encoded).map_err(|_| invalid())?);
                            }
                        }
                        FieldValue::Items(_) if data.len() != 1 => {
                            out.push('[');
                            for text in data {
                                out.push_str(&hex(&text));
                            }
                            out.push(']');
                        }
                        _ => out.push_str(&hex(&data[0].replace('\n', "\r"))),
                    }
                    out.push_str(" >>\n");
                }
                // Any words could be those of a button here, so there is no value at all.
                Format::Xfdf if *current == FieldValue::On(None) && has_words(&f, "Off") => {
                    write!(out, r#"<field name="{}"/>"#, xml_text(&f.name)?).unwrap();
                }
                Format::Xfdf => {
                    write!(out, r#"<field name="{}">"#, xml_text(&f.name)?).unwrap();
                    if data.is_empty() {
                        out.push_str("<value/>");
                    }
                    for text in data {
                        write!(out, "<value>{}</value>", xml_text(&text)?).unwrap();
                    }
                    out.push_str("</field>");
                }
            }
            if out.len() + record.len() > MAX_BYTES - 100 {
                return Err(invalid());
            }
        }
    }
    if seen.is_empty() {
        return Err(invalid());
    }
    if format == Format::Csv {
        out.push_str("\r\n");
        out.push_str(&record);
    }
    out += match format {
        Format::Csv => "\r\n",
        Format::Fdf => "] >> >>\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF\n",
        Format::Xfdf => "</fields></xfdf>",
    };
    tracing::debug!(?format, fields = seen.len(), "exported form data");
    Ok(out.into_bytes())
}

enum Data {
    Text(Vec<String>),
    List(Vec<String>),
    State(Vec<u8>),
    /// A field of an XFDF file that has no value, not even an empty one.
    NoValue,
    Invalid,
}

struct Batch {
    fields: Vec<(String, Data)>,
    remaining: usize,
}
impl Batch {
    fn charge(&mut self, bytes: usize) -> Option<()> {
        self.remaining = self.remaining.checked_sub(bytes + 16)?;
        Some(())
    }
    fn name(&mut self, parent: &str, part: &str) -> Option<String> {
        self.charge(parent.len() + part.len())?;
        if part.is_empty() || part.contains('\0') {
            return None;
        }
        Some(if parent.is_empty() {
            part.into()
        } else {
            format!("{parent}.{part}")
        })
    }
    fn push(&mut self, name: String, data: Data) -> Option<()> {
        if self.fields.len() >= MAX_WIDGETS {
            return None;
        }
        self.fields.push((name, data));
        Some(())
    }
    fn xml(&mut self, parent: &str, list: roxmltree::Node<'_, '_>, depth: usize) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        for item in list.children().filter(|n| n.has_tag_name("field")) {
            let name = self.name(parent, item.attribute("name")?)?;
            let mut values = Vec::new();
            let mut kids = false;
            for child in item.children().filter(|n| n.is_element()) {
                if child.has_tag_name("field") {
                    kids = true;
                }
                if child.has_tag_name("value") {
                    let text = child
                        .descendants()
                        .filter(|n| n.is_text())
                        .filter_map(|n| n.text())
                        .collect::<String>();
                    self.charge(text.len())?;
                    values.push(text);
                }
            }
            if kids {
                self.xml(&name, item, depth + 1)?;
            }
            if !values.is_empty() {
                self.push(name, Data::Text(values))?;
            } else if !kids {
                self.push(name, Data::NoValue)?;
            }
        }
        Some(())
    }
    fn xfdf(&mut self, bytes: &[u8]) -> Option<()> {
        let xml = crate::publication::xml(
            std::str::from_utf8(bytes)
                .ok()?
                .trim_start_matches('\u{feff}'),
            150_000,
        )
        .ok()?;
        let root = xml.root_element();
        if !root.has_tag_name("xfdf") {
            return None;
        }
        self.xml("", root.children().find(|n| n.has_tag_name("fields"))?, 0)
    }
}

// FDF has a trailer but usually no cross-reference table. Read its objects once and follow
// only references reachable through /Root /FDF /Fields, bounding both nesting and expansion.
struct Fdf<'a> {
    objects: HashMap<ObjectIdentifier, HObject<'a>>,
    visited: HashSet<ObjectIdentifier>,
}
impl<'a> Fdf<'a> {
    fn resolve(&self, item: MaybeRef<HObject<'a>>) -> Option<HObject<'a>> {
        match item {
            MaybeRef::NotRef(o) => Some(o),
            MaybeRef::Ref(r) => self.objects.get(&ObjectIdentifier::from(r)).cloned(),
        }
    }
    fn get(&self, dict: &HDict<'a>, key: &[u8]) -> Option<HObject<'a>> {
        self.resolve(dict.get_raw(key)?)
    }
    fn text(batch: &mut Batch, s: &HString<'_>) -> Option<String> {
        let bytes = s.as_bytes();
        batch.charge(bytes.len())?;
        Some(decode_pdf_string_bounded(bytes, bytes.len()))
    }
    fn data(&self, batch: &mut Batch, obj: HObject<'a>) -> Option<Data> {
        Some(match obj {
            HObject::String(s) => Data::Text(vec![Self::text(batch, &s)?]),
            HObject::Name(n) => {
                batch.charge(n.len())?;
                Data::State(n.to_vec())
            }
            HObject::Array(a) => {
                let mut items = Vec::new();
                for item in a.raw_iter() {
                    let HObject::String(s) = self.resolve(item)? else {
                        return Some(Data::Invalid);
                    };
                    items.push(Self::text(batch, &s)?);
                }
                Data::List(items)
            }
            _ => Data::Invalid,
        })
    }
    fn fields(
        &mut self,
        batch: &mut Batch,
        parent: &str,
        list: HArray<'a>,
        depth: usize,
    ) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        for item in list.raw_iter() {
            if let MaybeRef::Ref(r) = &item {
                if !self.visited.insert(ObjectIdentifier::from(*r)) {
                    return None;
                }
            }
            let d = self.resolve(item)?.into_dict()?;
            let HObject::String(s) = self.get(&d, b"T")? else {
                return None;
            };
            let part = Self::text(batch, &s)?;
            let name = batch.name(parent, &part)?;
            if d.contains_key(b"Kids") {
                self.fields(
                    batch,
                    &name,
                    self.get(&d, b"Kids")?.into_array()?,
                    depth + 1,
                )?;
            }
            if d.contains_key(b"V") {
                let data = self.data(batch, self.get(&d, b"V")?)?;
                batch.push(name, data)?;
            } else if !d.contains_key(b"Kids") {
                batch.push(name, Data::Invalid)?;
            }
        }
        Some(())
    }
    fn read(batch: &mut Batch, bytes: &'a [u8]) -> Option<()> {
        let mut r = PdfReader::new(bytes);
        let ctx = ReaderContext::dummy();
        let mut file = Self {
            objects: HashMap::new(),
            visited: HashSet::new(),
        };
        loop {
            r.skip_white_spaces_and_comments();
            if r.forward_tag(b"trailer").is_some() {
                break;
            }
            let id = r.read_with_context::<ObjectIdentifier>(&ctx)?;
            r.skip_white_spaces_and_comments();
            let value = r.read_with_context::<HObject<'_>>(&ctx)?;
            if file.objects.insert(id, value).is_some() || file.objects.len() > MAX_WIDGETS * 4 {
                return None;
            }
            r.skip_white_spaces_and_comments();
            r.forward_tag(b"endobj")?;
        }
        r.skip_white_spaces_and_comments();
        let trailer = r.read_with_context::<HDict<'_>>(&ctx)?;
        let root = file.get(&trailer, b"Root")?.into_dict()?;
        let form = file.get(&root, b"FDF")?.into_dict()?;
        let fields = file.get(&form, b"Fields")?.into_array()?;
        file.fields(batch, "", fields, 0)
    }
}

/// The value for a field that has the value `now`.
fn incoming(
    f: &RawField,
    now: &FieldValue,
    data: Data,
) -> std::result::Result<FieldValue, Rejection> {
    if f.read_only || f.calculated {
        return Err(Rejection::Field(FieldProblem::ReadOnly));
    }
    if matches!(f.kind, FieldKind::CheckBox | FieldKind::Radio) {
        if is_off(f, &data) {
            if f.kind == FieldKind::Radio && f.flags & NO_OFF != 0 {
                return Err(Rejection::Choice);
            }
            return Ok(FieldValue::On(None));
        }
        let (name, is_state) = match data {
            Data::State(n) => (n, true),
            Data::Text(mut v) if v.len() == 1 => (v.remove(0).into_bytes(), false),
            _ => return Err(Rejection::Type),
        };
        let state = |w: &RawWidget| w.on == name;
        let words = |w: &RawWidget| w.export.as_deref().map(str::as_bytes) == Some(name.as_slice());
        let all = |is: &dyn Fn(&RawWidget) -> bool| -> Vec<usize> {
            (0..f.widgets.len())
                .filter(|i| is(&f.widgets[*i]))
                .collect()
        };
        // The words of one option can be the name of the state of another.
        let mut found = if is_state { all(&state) } else { all(&words) };
        if found.is_empty() {
            found = if is_state { all(&words) } else { all(&state) };
        }
        let at = *found.first().ok_or(Rejection::Choice)?;
        // Of several that fit, the one that is chosen stays. So does one that is on with them.
        let together = f.kind == FieldKind::CheckBox || f.flags & UNISON != 0;
        let fits = |i: usize| {
            let same = |k: &usize| f.widgets.get(i).is_some_and(|w| w.on == f.widgets[*k].on);
            found.contains(&i) || together && found.iter().any(same)
        };
        if matches!(now, FieldValue::On(Some(i)) if fits(*i)) {
            return Ok(now.clone());
        }
        let twin = |i: &usize| f.widgets[*i].on == f.widgets[at].on;
        if !found.iter().all(twin) {
            return Err(Rejection::SameWords);
        }
        return Ok(FieldValue::On(Some(at)));
    }
    let mut values = match data {
        Data::Text(values) => values,
        Data::List(values) if f.kind == FieldKind::List => values,
        _ => return Err(Rejection::Type),
    };
    let options: HashMap<String, usize> = (0..f.options.len()).map(|i| (option(f, i), i)).collect();
    let index = |value: &str| {
        options
            .get(value)
            .copied()
            .or_else(|| f.options.iter().position(|(_, label)| label == value))
    };
    if f.kind == FieldKind::List {
        if values.len() > 1 && f.flags & MULTIPLE == 0 {
            return Err(Rejection::Type);
        }
        if values.len() == 1 && values[0].is_empty() && index("").is_none() {
            values.clear();
        }
        let items = values
            .iter()
            .map(|s| index(s).ok_or(Rejection::Choice))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        return Ok(FieldValue::Items(items));
    }
    if values.len() != 1 {
        return Err(Rejection::Type);
    }
    let mut text = unix_lines(&values.remove(0));
    if f.kind == FieldKind::Combo {
        if let Some(i) = index(&text) {
            text = f.options[i].1.clone();
        } else if !text.is_empty() && f.flags & EDIT == 0 {
            return Err(Rejection::Choice);
        }
    }
    if text.chars().any(|c| {
        c.is_control() && !(c == '\n' && f.kind == FieldKind::Text && f.flags & MULTILINE != 0)
            || matches!(c as u32, 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2069 | 0xFEFF)
    }) {
        return Err(Rejection::Type);
    }
    Ok(FieldValue::Text(text))
}

/// A radio group without a choice stays without one. Taking a choice back is another matter.
fn nothing_chosen(field: &RawField, now: &FieldValue, data: &Data) -> bool {
    field.kind == FieldKind::Radio
        && !field.read_only
        && *now == FieldValue::On(None)
        && is_off(field, data)
}

/// Validate the whole input before editing. Valid entries and dependent calculations are one
/// undo step. Invalid entries are reported individually, without exposing their contents.
pub fn import(edit: &mut EditSession, bytes: &[u8], font: &Arc<[u8]>) -> Result<Report> {
    if bytes.len() > MAX_BYTES {
        return Err(invalid());
    }
    let mut batch = Batch {
        fields: Vec::new(),
        remaining: MAX_FORM_TEXT,
    };
    if bytes.starts_with(b"%FDF-") {
        Fdf::read(&mut batch, bytes)
    } else {
        batch.xfdf(bytes)
    }
    .ok_or_else(invalid)?;
    if batch.fields.is_empty() {
        return Err(invalid());
    }

    let mut fields = BTreeMap::new();
    let mut targets = HashMap::new();
    let pages = active_widgets(edit)?;
    for source in edit.active_source_indices() {
        let raw = read_form(edit.form_source(source)?.as_ref());
        for (field, f) in raw.iter().enumerate() {
            if !f.widgets.iter().any(|w| pages.contains(&(source, w.page))) {
                continue;
            }
            targets
                .entry(f.name.clone())
                .and_modify(|id| *id = None)
                .or_insert(Some(FieldId { source, field }));
        }
        fields.insert(source, raw);
    }
    let mut seen = HashSet::new();
    for (name, _) in &batch.fields {
        if !seen.insert(name.as_str()) {
            targets.insert(name.clone(), None);
        }
    }
    let mut report = Report::default();
    let mut changes = BTreeMap::new();
    for (name, data) in batch.fields {
        let issue = match targets.get(&name).copied() {
            None => Rejection::Unknown,
            Some(None) => Rejection::Ambiguous,
            Some(Some(id)) => {
                let field = &fields[&id.source][id.field];
                let entries = &edit.current.marks.entries.values;
                let now = entries.get(&(id.source, id.field)).unwrap_or(&field.value);
                if nothing_chosen(field, now, &data) {
                    continue;
                }
                match incoming(field, now, data) {
                    Err(why) => why,
                    Ok(value) => match edit.prepare_field(id, field, value, font, true)? {
                        Err(why) => Rejection::Field(why),
                        Ok(value) => {
                            if let Some(value) = value {
                                changes.insert((id.source, id.field), value);
                            }
                            continue;
                        }
                    },
                }
            }
        };
        report.rejected.push((name, issue));
    }
    report.changed = changes.len();
    if !changes.is_empty() {
        fields.retain(|source, _| {
            changes
                .range((*source, 0)..=(*source, usize::MAX))
                .next()
                .is_some()
        });
        for &source in fields.keys() {
            edit.ensure_markable(source)?;
        }
        edit.push_undo_checkpoint();
        let entries = &mut Arc::make_mut(&mut edit.current.marks).entries;
        entries.font = Some(Arc::clone(font));
        entries.values.extend(changes);
        for (source, raw) in fields {
            calculate::update(&raw, entries, source);
        }
    }
    tracing::debug!(
        changed = report.changed,
        rejected = report.rejected.len(),
        "imported form data"
    );
    Ok(report)
}
