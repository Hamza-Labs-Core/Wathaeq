// SPDX-License-Identifier: MPL-2.0
//! Reading, creating and filling in AcroForm fields.
//!
//! Values live in the undoable patch of an [`EditSession`] and are written with a drawn
//! appearance, so every reader shows them. Scripts in the file never run. The few standard
//! format calls most forms use are read as plain settings instead.

mod calculate;
pub(crate) mod design;
pub mod exchange;
mod slots;
use crate::document::{Document, Rect};
use crate::error::{Error, Result};
use crate::limits::Limits;
use crate::marks::{EditNotice, Quad};
use crate::overlay::form_text::{Ruler, TextFont};
use crate::overlay::wrap::wrap_words;
use crate::pages::EditSession;
use crate::preflight::decode_stream_bounded;
use crate::security::decode_pdf_string_bounded;
use crate::writer::{
    convert_dict_preserving_refs, convert_maybe_ref_preserving, PdfBuilder, PdfVal,
};
pub use design::{DesignProblem, FieldDesign, FieldShape, FieldTool};
use hayro_syntax::object::{
    Array as HArray, Dict as HDict, MaybeRef, Name as HName, Object as HObject, ObjectIdentifier,
    Stream as HStream, String as HString,
};
pub use slots::SignatureSlot;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::Arc;

/// Most boxes read from one document.
const MAX_WIDGETS: usize = 20_000;
/// Longest value kept for one field, in characters.
pub const MAX_FIELD_TEXT: usize = 32_000;
const MAX_OPTIONS: usize = 4_096;
/// Most choices kept for all lists of a form together.
const MAX_CHOICES: usize = 100_000;
/// Most text read from one form, in bytes. Real forms stay far below it.
const MAX_FORM_TEXT: usize = 64 * 1024 * 1024;
/// A longer font setting is not one.
const MAX_STYLE: usize = 4_096;

type ObjId = (u32, u16);

/// What a field asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FieldKind {
    /// Typed text.
    Text,
    /// A box to tick.
    CheckBox,
    /// One of several round buttons.
    Radio,
    /// A list with every option in view.
    List,
    /// A drop-down list.
    Combo,
}

/// How a text field wants its value written.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FieldFormat {
    /// Any text.
    #[default]
    Plain,
    /// A date in a pattern such as `dd/mm/yyyy`.
    Date(String),
    /// A number with this many decimals, separator style and currency sign.
    Number {
        /// Digits after the decimal mark.
        decimals: usize,
        /// 0 `1,234.5`, 1 `1234.5`, 2 `1.234,5`, 3 `1234,5`, 4 `1'234.5`.
        style: u8,
        /// Sign drawn beside the number.
        currency: String,
        /// The sign comes first.
        before: bool,
        /// Shown as a percentage.
        percent: bool,
        /// Negative numbers are drawn in brackets.
        brackets: bool,
    },
    /// Digits in groups: 0 `12345`, 1 `12345-6789`, 2 a telephone number, 3 `123-45-6789`.
    Digits(u8),
}

/// Why a value was not accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldProblem {
    /// The author locked the field.
    ReadOnly,
    /// Not a date in this pattern.
    Date(String),
    /// Not a number.
    Number,
    /// Needs exactly this many digits.
    Digits(usize),
    /// The font for filled-in text has no such letter.
    Letter(char),
    /// More characters than the field takes.
    TooLong(usize),
}

/// Name of a field within one editing session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FieldId {
    source: usize,
    field: usize,
}

/// A value to put into a field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldValue {
    /// Text of a text field or drop-down list.
    Text(String),
    /// The box that is on, as a position in [`FormField::widgets`].
    On(Option<usize>),
    /// Chosen options of a list.
    Items(Vec<usize>),
}

/// One box of a field on a page.
#[derive(Debug, Clone, PartialEq)]
pub struct FormWidget {
    /// Zero-based position of its page in the edited document. `None` when that page was
    /// removed or the box is hidden.
    pub page: Option<usize>,
    /// Corners in PDF user space.
    pub quad: Quad,
    /// First box of the field that is switched on and off together with this one.
    pub twin: usize,
    /// What a radio button stands for. Empty for other boxes.
    pub option: String,
}

/// A field as shown to the person filling in the form.
#[derive(Debug, Clone, PartialEq)]
pub struct FormField {
    /// Identity for later changes.
    pub id: FieldId,
    /// What it asks for.
    pub kind: FieldKind,
    /// The author's description, or the field's own name.
    pub label: String,
    /// The author's description was given.
    pub described: bool,
    /// Current text, as typed.
    pub text: String,
    /// The box that is on.
    pub on: Option<usize>,
    /// Chosen options.
    pub items: Vec<usize>,
    /// What each option shows.
    pub options: Vec<String>,
    /// Must be filled in.
    pub required: bool,
    /// Cannot be changed.
    pub read_only: bool,
    /// Takes several lines.
    pub multiline: bool,
    /// Several options can be chosen.
    pub multiple: bool,
    /// Text that is not in the list is accepted.
    pub editable: bool,
    /// Most characters accepted.
    pub max_len: Option<usize>,
    /// Value format.
    pub format: FieldFormat,
    /// Text size in points, 0 to fit the box.
    pub font_size: f32,
    /// Its boxes.
    pub widgets: Vec<FormWidget>,
}

impl FormField {
    /// Nothing has been entered.
    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.on.is_none() && self.items.is_empty()
    }
}

/// Every field of the edited document.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Form {
    /// Fields, in the order they were found.
    pub fields: Vec<FormField>,
    /// Tab order, as positions of a field and one of its boxes.
    pub order: Vec<(usize, usize)>,
    /// Fields whose value a script in the file would work out or check.
    pub scripted: usize,
    /// Names of fields whose calculations or checks need manual review.
    pub review: Vec<String>,
    /// The file carries a second, Adobe-only copy of the form, which filling in drops.
    pub second_copy: bool,
    /// The form exists only in Adobe's XFA format and cannot be filled in here.
    pub adobe_only: bool,
}

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

struct RawWidget {
    page: usize,
    id: ObjId,
    rect: [f64; 4],
    on: Vec<u8>,
    /// What a radio button or check box stands for, when its field has a list of that.
    export: Option<String>,
    hidden: bool,
}

impl RawWidget {
    /// What a button stands for, for people and for data files.
    fn option(&self) -> String {
        match &self.export {
            Some(text) => text.clone(),
            None => String::from_utf8_lossy(&self.on).into_owned(),
        }
    }
}

struct RawField {
    name: String,
    calculated: bool,
    formula: Option<calculate::Formula>,
    label: String,
    described: bool,
    kind: FieldKind,
    flags: i64,
    /// The dictionaries that hold the value. Several when a name is used more than once.
    ids: Vec<ObjId>,
    widgets: Vec<RawWidget>,
    /// What is stored, and what is shown.
    options: Choices,
    max_len: Option<usize>,
    value: FieldValue,
    default: FieldValue,
    da: Vec<u8>,
    align: Option<i32>,
    format: FieldFormat,
    scripted: bool,
    read_only: bool,
    top: usize,
}

const READ_ONLY: i64 = 1;
const REQUIRED: i64 = 1 << 1;
const MULTILINE: i64 = 1 << 12;
const PASSWORD: i64 = 1 << 13;
const NO_OFF: i64 = 1 << 14;
const RADIO: i64 = 1 << 15;
const PUSH: i64 = 1 << 16;
const COMBO: i64 = 1 << 17;
const EDIT: i64 = 1 << 18;
const FILE: i64 = 1 << 20;
const MULTIPLE: i64 = 1 << 21;
const COMB: i64 = 1 << 24;
const UNISON: i64 = 1 << 25;

fn obj_id(id: ObjectIdentifier) -> Option<ObjId> {
    Some((id.obj_number, u16::try_from(id.gen_number).ok()?))
}

fn acro_form<'a>(doc: &'a Document) -> Option<HDict<'a>> {
    let xref = doc.raw_pdf().xref();
    xref.get::<HDict<'_>>(xref.root_id())?
        .get::<HDict<'_>>(b"AcroForm")
}

/// The dictionary and those it inherits from, nearest first.
fn lineage<'a>(dict: &HDict<'a>) -> Vec<HDict<'a>> {
    let mut out = vec![dict.clone()];
    while out.len() < 32 {
        let last = &out[out.len() - 1];
        match last.get::<HDict<'a>>(b"Parent") {
            Some(p) if out.iter().all(|d| d.obj_id() != p.obj_id()) => out.push(p),
            _ => break,
        }
    }
    out
}

/// What a dictionary has under `key`. Null, and what points to nothing, is the same as no entry.
fn entry<'a>(dict: &HDict<'a>, key: &[u8]) -> Option<HObject<'a>> {
    dict.get::<HObject<'a>>(key)
        .filter(|object| !matches!(object, HObject::Null(_)))
}

/// Reads text of a form, up to one limit for the whole form. Fields can share objects, so a
/// small file could otherwise ask for the same long text thousands of times.
struct Reader {
    limits: Limits,
    /// Bytes left. Zero stops the reading of the form.
    left: Cell<usize>,
    choices: Cell<usize>,
    lists: RefCell<HashMap<ObjId, (Choices, usize)>>,
}

/// What a list stores and shows.
type Choices = Arc<[(PdfVal, String)]>;

impl Reader {
    fn new(limits: Limits) -> Self {
        Self {
            limits,
            left: Cell::new(MAX_FORM_TEXT),
            choices: Cell::new(MAX_CHOICES),
            lists: RefCell::default(),
        }
    }

    fn spent(&self) -> bool {
        self.left.get() == 0
    }

    fn charge(&self, bytes: usize) -> Option<()> {
        let left = self.left.get().saturating_sub(bytes);
        self.left.set(left);
        (left > 0).then_some(())
    }

    fn decode(&self, raw: &[u8]) -> Option<String> {
        let cap = self.limits.max_string_bytes;
        self.charge(raw.len().min(cap))?;
        Some(decode_pdf_string_bounded(raw, cap))
    }

    fn text(&self, dict: &HDict<'_>, key: &[u8]) -> Option<String> {
        if let Some(s) = dict.get::<HString<'_>>(key) {
            return self.decode(s.as_bytes());
        }
        if let Some(n) = dict.get::<HName<'_>>(key) {
            self.charge(n.as_ref().len())?;
            return Some(String::from_utf8_lossy(n.as_ref()).into_owned());
        }
        let stream = dict.get::<HStream<'_>>(key)?;
        match decode_stream_bounded(&stream, self.limits, self.left.get(), None, true, None) {
            Ok((data, len)) => {
                self.charge(len)?;
                self.decode(&data?)
            }
            Err(_) => {
                self.charge(self.limits.max_string_bytes)?;
                None
            }
        }
    }

    /// The choices of a list. `None` when the form has too many to read them all.
    fn choices(&self, chain: &[HDict<'_>]) -> Option<Choices> {
        let Some(holder) = chain.iter().find(|d| d.get::<HArray<'_>>(b"Opt").is_some()) else {
            return Some(Arc::from([]));
        };
        let id = holder
            .get_ref(b"Opt")
            .and_then(|r| obj_id(ObjectIdentifier::from(r)));
        let known = id.and_then(|id| self.lists.borrow().get(&id).cloned());
        let (list, size) = match known {
            Some((list, size)) => {
                self.charge(size)?;
                (list, size)
            }
            None => {
                let before = self.left.get();
                let list = self.read_choices(&holder.get::<HArray<'_>>(b"Opt")?)?;
                (list, before - self.left.get())
            }
        };
        if let Some(id) = id {
            let mut lists = self.lists.borrow_mut();
            lists.entry(id).or_insert_with(|| (Arc::clone(&list), size));
        }
        let left = self.choices.get().checked_sub(list.len())?;
        self.choices.set(left);
        Some(list)
    }

    fn read_choices(&self, list: &HArray<'_>) -> Option<Choices> {
        let text = |s: HString<'_>| {
            Some((
                PdfVal::Str(s.as_bytes().to_vec()),
                self.decode(s.as_bytes())?,
            ))
        };
        list.iter::<HObject<'_>>()
            .take(MAX_OPTIONS)
            .map(|o| {
                self.charge(16)?;
                Some(match o {
                    HObject::String(s) => text(s)?,
                    HObject::Array(a) => {
                        let mut parts = a.iter::<HString<'_>>();
                        match (parts.next(), parts.next()) {
                            (Some(stored), Some(shown)) => (text(stored)?.0, text(shown)?.1),
                            (Some(one), None) => text(one)?,
                            _ => (PdfVal::Null, String::new()),
                        }
                    }
                    _ => (PdfVal::Null, String::new()),
                })
            })
            .collect()
    }

    /// What the buttons of a group stand for, by the order of its buttons. The first of `chain` is
    /// the group, and the others are those it inherits from. `None` without a list, or with one
    /// that does not fit the buttons. Then the names of the states are all there is.
    fn exports(&self, chain: &[HDict<'_>], id: ObjId) -> Option<Vec<(ObjId, String)>> {
        let group = chain.first()?;
        let list = chain.iter().find_map(|d| entry(d, b"Opt"))?.into_array()?;
        let kids = match entry(group, b"Kids") {
            Some(kids) => Some(kids.into_array()?),
            None => None,
        };
        // Many groups can inherit the same long list, so each reads no more than it has buttons.
        let most = MAX_OPTIONS + 1;
        let count = kids
            .as_ref()
            .map_or(1, |kids| kids.raw_iter().take(most).count());
        self.charge(16 * count)?;
        if count == most || list.raw_iter().take(count + 1).count() != count {
            return None;
        }
        let buttons: Vec<_> = if let Some(kids) = kids {
            let ids = kids.raw_iter().map(|kid| match kid {
                MaybeRef::Ref(r) => obj_id(r.into()),
                MaybeRef::NotRef(_) => None,
            });
            let ids = ids.collect::<Option<Vec<_>>>()?;
            let states: Vec<_> = kids.iter::<HDict<'_>>().map(|kid| on_state(&kid)).collect();
            if states.len() != ids.len() {
                return None;
            }
            ids.into_iter().zip(states).collect()
        } else {
            vec![(id, on_state(group))]
        };
        let words = list
            .iter::<HString<'_>>()
            .map(|s| self.decode(s.as_bytes()))
            .collect::<Option<Vec<_>>>()?;
        if words.len() != count {
            return None;
        }
        // A state with the number of another button may mean the option of that one.
        let clear = buttons.iter().enumerate().all(|(i, (_, state))| {
            let named = state.as_deref().and_then(place_in_list);
            named
                .and_then(|k| words.get(k))
                .is_none_or(|w| *w == words[i])
        });
        clear.then(|| buttons.into_iter().map(|b| b.0).zip(words).collect())
    }
}

/// The place in the list of options that the name of a state is the number of.
fn place_in_list(state: &[u8]) -> Option<usize> {
    let text = std::str::from_utf8(state).ok()?;
    let place = text.parse::<usize>().ok()?;
    (place.to_string() == text).then_some(place)
}

fn unix_lines(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

/// Read a value stored under `key` the way `kind` uses it.
fn read_value(
    reader: &Reader,
    chain: &[HDict<'_>],
    key: &[u8],
    kind: FieldKind,
    options: &Choices,
) -> FieldValue {
    let cap = reader.limits.max_string_bytes;
    let holder = chain.iter().find(|d| d.contains_key(key));
    let plain = holder
        .and_then(|d| reader.text(d, key))
        .map(|t| unix_lines(&t));
    let mut places: HashMap<String, usize> = HashMap::new();
    if holder.is_some() && matches!(kind, FieldKind::Combo | FieldKind::List) {
        for (i, (stored, shown)) in options.iter().enumerate() {
            if let PdfVal::Str(s) = stored {
                places.entry(decode_pdf_string_bounded(s, cap)).or_insert(i);
            }
            places.entry(shown.clone()).or_insert(i);
        }
    }
    match kind {
        FieldKind::Text => FieldValue::Text(plain.unwrap_or_default()),
        FieldKind::Combo => {
            let t = plain.unwrap_or_default();
            FieldValue::Text(places.get(&t).map_or(t, |i| options[*i].1.clone()))
        }
        FieldKind::List => {
            let mut items: Vec<usize> = match plain {
                Some(t) => places.get(&t).copied().into_iter().collect(),
                None => holder
                    .and_then(|d| d.get::<HArray<'_>>(key))
                    .map(|a| {
                        a.iter::<HString<'_>>()
                            .take(MAX_OPTIONS)
                            .map_while(|s| reader.decode(s.as_bytes()))
                            .filter_map(|s| places.get(&s).copied())
                            .collect()
                    })
                    .unwrap_or_default(),
            };
            items.sort_unstable();
            items.dedup();
            FieldValue::Items(items)
        }
        // Filled in once the boxes are known.
        FieldKind::CheckBox | FieldKind::Radio => FieldValue::On(None),
    }
}

/// Text of a script, only ever read.
fn script(reader: &Reader, actions: &HDict<'_>, key: &[u8]) -> Option<String> {
    reader.text(&actions.get::<HDict<'_>>(key)?, b"JS")
}

/// The arguments of a script that is nothing but one call of `name`.
fn sole_call(js: &str, name: &str) -> Option<Vec<String>> {
    let rest = js.trim().trim_end_matches(';').trim_end();
    let inner = rest
        .strip_prefix(name)?
        .trim_start()
        .strip_prefix('(')?
        .strip_suffix(')')?;
    let mut args = vec![String::new()];
    let mut quote = None;
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        let arg = args.last_mut()?;
        match (quote, c) {
            (Some(_), '\\') => match chars.next()? {
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    arg.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                }
                other => arg.push(other),
            },
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => arg.push(c),
            (None, '"' | '\'') => quote = Some(c),
            (None, ',') => args.push(String::new()),
            (None, '(' | ')' | ';' | '{' | '}' | '+') => return None,
            (None, _) if c.is_whitespace() => {}
            (None, _) => arg.push(c),
        }
    }
    quote.is_none().then_some(args)
}

fn known_format(js: &str) -> Option<FieldFormat> {
    const DATES: [&str; 14] = [
        "m/d",
        "m/d/yy",
        "mm/dd/yy",
        "mm/yy",
        "d-mmm",
        "d-mmm-yy",
        "dd-mmm-yy",
        "yy-mm-dd",
        "mmm-yy",
        "mmmm-yy",
        "mmm d, yyyy",
        "mmmm d, yyyy",
        "m/d/yy h:MM tt",
        "m/d/yy HH:MM",
    ];
    let int = |args: &[String], i: usize| args.get(i).and_then(|a| a.parse::<usize>().ok());
    let date = |p: &str| date_parts(p).map(|_| FieldFormat::Date(p.to_string()));
    for name in ["AFDate_FormatEx", "AFDate_KeystrokeEx"] {
        if let Some(args) = sole_call(js, name) {
            return date(args.first()?);
        }
    }
    for name in ["AFDate_Format", "AFDate_Keystroke"] {
        if let Some(args) = sole_call(js, name) {
            return date(DATES.get(int(&args, 0)?)?);
        }
    }
    for name in ["AFNumber_Format", "AFNumber_Keystroke"] {
        if let Some(args) = sole_call(js, name) {
            return Some(FieldFormat::Number {
                decimals: int(&args, 0)?.min(10),
                style: u8::try_from(int(&args, 1)?).ok().filter(|s| *s < 5)?,
                currency: args.get(4).cloned().unwrap_or_default(),
                before: args.get(5).is_some_and(|a| a == "true"),
                percent: false,
                brackets: int(&args, 2).is_some_and(|n| n >= 2),
            });
        }
    }
    for name in ["AFPercent_Format", "AFPercent_Keystroke"] {
        if let Some(args) = sole_call(js, name) {
            return Some(FieldFormat::Number {
                decimals: int(&args, 0)?.min(10),
                style: u8::try_from(int(&args, 1)?).ok().filter(|s| *s < 5)?,
                currency: String::new(),
                before: false,
                percent: true,
                brackets: false,
            });
        }
    }
    for name in ["AFSpecial_Format", "AFSpecial_Keystroke"] {
        if let Some(args) = sole_call(js, name) {
            return u8::try_from(int(&args, 0)?)
                .ok()
                .filter(|n| *n < 4)
                .map(FieldFormat::Digits);
        }
    }
    None
}

/// Format settings, and whether the field depends on a script beyond them.
fn read_format(reader: &Reader, chain: &[HDict<'_>]) -> (FieldFormat, bool) {
    let Some(aa) = chain.iter().find_map(|d| d.get::<HDict<'_>>(b"AA")) else {
        if chain
            .iter()
            .any(|d| d.get::<bool>(b"WathaeqISODate") == Some(true))
        {
            return (FieldFormat::Date("yyyy-mm-dd".into()), false);
        }
        return (FieldFormat::Plain, false);
    };
    let mut format = FieldFormat::Plain;
    let mut scripted = aa.contains_key(b"V");
    for key in [&b"F"[..], b"K"] {
        let Some(js) = script(reader, &aa, key) else {
            continue;
        };
        match known_format(&js) {
            Some(f) if format == FieldFormat::Plain => format = f,
            Some(_) => {}
            None => scripted |= !js.trim().is_empty(),
        }
    }
    (format, scripted)
}

/// The name of the state that switches a box on.
fn on_state(widget: &HDict<'_>) -> Option<Vec<u8>> {
    let normal = widget.get::<HDict<'_>>(b"AP")?.get::<HDict<'_>>(b"N")?;
    let found = normal
        .keys()
        .map(|k| k.as_ref().to_vec())
        .find(|k| k != b"Off");
    found
}

fn read_form(doc: &Document) -> Vec<RawField> {
    let Some(acro) = acro_form(doc) else {
        return Vec::new();
    };
    let limits = doc.limits();
    let reader = Reader::new(limits);
    let style = |d: &HDict<'_>| {
        d.get::<HString<'_>>(b"DA")
            .filter(|s| s.as_bytes().len() <= MAX_STYLE)
            .map(|s| s.as_bytes().to_vec())
    };
    let xref = doc.raw_pdf().xref();
    let mut fields: Vec<RawField> = Vec::new();
    let mut by_name: HashMap<(String, FieldKind), usize> = HashMap::new();
    let mut exports: HashMap<ObjId, HashMap<ObjId, String>> = HashMap::new();
    let mut seen = 0usize;
    for (page, raw) in doc.raw_pdf().pages().iter().enumerate() {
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
                return fields;
            }
            let chain = lineage(&widget);
            let Some(ty) = chain.iter().find_map(|d| d.get::<HName<'_>>(b"FT")) else {
                continue;
            };
            let flags = chain
                .iter()
                .find_map(|d| d.get::<i32>(b"Ff"))
                .map_or(0, i64::from);
            let kind = match ty.as_ref() {
                b"Tx" => FieldKind::Text,
                b"Btn" if flags & PUSH != 0 => continue,
                b"Btn" if flags & RADIO != 0 => FieldKind::Radio,
                b"Btn" => FieldKind::CheckBox,
                b"Ch" if flags & COMBO != 0 => FieldKind::Combo,
                b"Ch" => FieldKind::List,
                _ => continue,
            };
            // A box without a name of its own belongs to its parent.
            let holder = if widget.contains_key(b"T") || chain.len() < 2 {
                &chain[0]
            } else {
                &chain[1]
            };
            let holder_id = if holder.obj_id() == widget.obj_id() {
                Some(id)
            } else {
                holder.obj_id().and_then(obj_id)
            };
            let Some(holder_id) = holder_id else { continue };
            let Some(r) = widget.get::<hayro_syntax::object::Rect>(b"Rect") else {
                continue;
            };
            let rect = [
                r.x0.min(r.x1),
                r.y0.min(r.y1),
                r.x0.max(r.x1),
                r.y0.max(r.y1),
            ];
            let mut names: Vec<String> =
                chain.iter().filter_map(|d| reader.text(d, b"T")).collect();
            if reader.spent() {
                return fields;
            }
            names.reverse();
            let name = if names.is_empty() {
                format!("\u{0}{}", holder_id.0)
            } else {
                names.join(".")
            };
            let index = *by_name.entry((name.clone(), kind)).or_insert_with(|| {
                let listed = matches!(kind, FieldKind::Combo | FieldKind::List);
                let options = if listed {
                    reader.choices(&chain)
                } else {
                    Some(Arc::from([]))
                };
                // A list that cannot be read whole is left as it is.
                let whole = options.is_some();
                let options = options.unwrap_or_else(|| Arc::from([]));
                let (format, scripted) = if kind == FieldKind::Text || kind == FieldKind::Combo {
                    read_format(&reader, &chain)
                } else {
                    (FieldFormat::Plain, false)
                };
                let described = chain.iter().find_map(|d| reader.text(d, b"TU"));
                let da = chain
                    .iter()
                    .find_map(&style)
                    .or_else(|| style(&acro))
                    .unwrap_or_default();
                let calculation = chain
                    .iter()
                    .filter_map(|d| d.get::<HDict<'_>>(b"AA"))
                    .find(|aa| aa.contains_key(b"C"));
                let formula = calculation.as_ref().and_then(|aa| {
                    let action = aa.get::<HDict<'_>>(b"C")?;
                    if kind != FieldKind::Text
                        || flags & (PASSWORD | FILE) != 0
                        || action.contains_key(b"Next")
                        || action
                            .get::<HName<'_>>(b"S")
                            .is_some_and(|n| n.as_ref() != b"JavaScript")
                    {
                        return None;
                    }
                    // Reject an incomplete action instead of accepting a valid prefix.
                    let cap = reader.limits.max_string_bytes;
                    let js = if let Some(s) = action.get::<HString<'_>>(b"JS") {
                        if s.as_bytes().len() > cap {
                            return None;
                        }
                        reader.decode(s.as_bytes())?
                    } else {
                        let stream = action.get::<HStream<'_>>(b"JS")?;
                        let (data, len) = decode_stream_bounded(
                            &stream,
                            reader.limits,
                            reader.left.get(),
                            None,
                            true,
                            None,
                        )
                        .ok()?;
                        reader.charge(len)?;
                        let data = data?;
                        if data.len() > cap {
                            return None;
                        }
                        reader.decode(&data)?
                    };
                    calculate::parse(&js)
                });
                fields.push(RawField {
                    name,
                    calculated: calculation.is_some(),
                    formula,
                    label: described
                        .clone()
                        .filter(|t| !t.trim().is_empty())
                        .or_else(|| names.last().cloned())
                        .unwrap_or_default(),
                    described: described.is_some_and(|t| !t.trim().is_empty()),
                    kind,
                    flags,
                    ids: Vec::new(),
                    widgets: Vec::new(),
                    value: read_value(&reader, &chain, b"V", kind, &options),
                    default: read_value(&reader, &chain, b"DV", kind, &options),
                    options,
                    max_len: chain
                        .iter()
                        .find_map(|d| d.get::<i32>(b"MaxLen"))
                        .and_then(|n| usize::try_from(n).ok())
                        .filter(|n| *n > 0 && kind == FieldKind::Text),
                    da,
                    align: chain
                        .iter()
                        .find_map(|d| d.get::<i32>(b"Q"))
                        .or_else(|| acro.get::<i32>(b"Q")),
                    format,
                    scripted,
                    // A password must not be stored in the file, and a chosen file's
                    // contents would be. Neither is filled in here.
                    read_only: flags & READ_ONLY != 0
                        || !whole
                        || kind == FieldKind::Text && flags & (PASSWORD | FILE) != 0,
                    top: chain
                        .iter()
                        .find_map(|d| d.get::<i32>(b"TI"))
                        .and_then(|n| usize::try_from(n).ok())
                        .unwrap_or(0),
                });
                fields.len() - 1
            });
            let export = if matches!(kind, FieldKind::Radio | FieldKind::CheckBox) {
                let known = exports.entry(holder_id).or_insert_with(|| {
                    // The group is read afresh. `holder` was reached from this box, and nothing
                    // that was read on the way to an object can be read again from there.
                    let group = ObjectIdentifier::new(holder_id.0, i32::from(holder_id.1));
                    let group = xref.get::<HDict<'_>>(group);
                    let list = group.and_then(|g| reader.exports(&lineage(&g), holder_id));
                    list.unwrap_or_default().into_iter().collect()
                });
                known.get(&id).cloned()
            } else {
                None
            };
            if reader.spent() {
                // The last field may be cut short.
                fields.truncate(index);
                return fields;
            }
            let field = &mut fields[index];
            if !field.ids.contains(&holder_id) {
                field.ids.push(holder_id);
            }
            let place = field.widgets.len();
            let on = on_state(&widget).unwrap_or_else(|| match kind {
                FieldKind::Radio => format!("Choice{}", place + 1).into_bytes(),
                _ => b"Yes".to_vec(),
            });
            if matches!(kind, FieldKind::Radio | FieldKind::CheckBox) {
                let state = widget
                    .get::<HName<'_>>(b"AS")
                    .or_else(|| chain.iter().find_map(|d| d.get::<HName<'_>>(b"V")));
                if state.is_some_and(|s| s.as_ref() == on) && field.value == FieldValue::On(None) {
                    field.value = FieldValue::On(Some(place));
                }
                let start = chain.iter().find_map(|d| d.get::<HName<'_>>(b"DV"));
                if start.is_some_and(|s| s.as_ref() == on) && field.default == FieldValue::On(None)
                {
                    field.default = FieldValue::On(Some(place));
                }
            }
            let shown = widget.get::<i32>(b"F").unwrap_or(0) & (2 | 32) == 0;
            field.widgets.push(RawWidget {
                page,
                id,
                rect,
                on,
                export,
                hidden: !shown || rect[2] - rect[0] < 1.0 || rect[3] - rect[1] < 1.0,
            });
        }
    }
    fields
}

// ---------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------

/// Order and shape of the parts of a date pattern, or `None` when it has other parts.
fn date_parts(pattern: &str) -> Option<Vec<(char, usize)>> {
    let mut out: Vec<(char, usize)> = Vec::new();
    let mut last = ' ';
    for c in pattern.chars() {
        if c.is_ascii_alphabetic() {
            if !matches!(c, 'd' | 'm' | 'y') {
                return None;
            }
            match out.last_mut() {
                Some((p, n)) if *p == c && last == c => *n += 1,
                _ => out.push((c, 1)),
            }
        }
        last = c;
    }
    let once = |p: char| out.iter().filter(|(c, _)| *c == p).count() == 1;
    (out.len() == 3 && once('d') && once('m') && once('y')).then_some(out)
}

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

fn western(c: char) -> char {
    match c as u32 {
        n @ 0x0660..=0x0669 => char::from(b'0' + (n - 0x0660) as u8),
        n @ 0x06F0..=0x06F9 => char::from(b'0' + (n - 0x06F0) as u8),
        0x066B => '.',
        0x066C => ',',
        _ => c,
    }
}

fn days_in(year: i32, month: u32) -> u32 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Write a date in a pattern such as `dd/mm/yyyy`.
pub fn write_date(pattern: &str, year: i32, month: u32, day: u32) -> String {
    let mut out = String::new();
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let n = chars[i..].iter().take_while(|x| **x == c).count();
        let name = MONTHS[(month.clamp(1, 12) - 1) as usize];
        let _ = match (c, n) {
            ('d', 1) => write!(out, "{day}"),
            ('d', _) => write!(out, "{day:02}"),
            ('m', 1) => write!(out, "{month}"),
            ('m', 2) => write!(out, "{month:02}"),
            ('m', 3) => write!(out, "{}", &name[..3]),
            ('m', _) => write!(out, "{name}"),
            ('y', 1 | 2) => write!(out, "{:02}", year.rem_euclid(100)),
            ('y', _) => write!(out, "{year:04}"),
            _ => {
                out.extend(std::iter::repeat_n(c, n));
                Ok(())
            }
        };
        i += n;
    }
    out
}

/// Read a date typed for a pattern, whatever separators were used.
pub fn read_date(pattern: &str, text: &str) -> Option<(i32, u32, u32)> {
    let parts = date_parts(pattern)?;
    let text: String = text.chars().map(western).collect();
    let words: Vec<&str> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if words.len() != 3 {
        return None;
    }
    let (mut y, mut m, mut d) = (0, 0, 0);
    // A year typed first is understood whatever the pattern.
    let iso = words[0].len() == 4 && parts[0].0 != 'y' && words[0].parse::<i32>().is_ok();
    let order = if iso {
        ['y', 'm', 'd']
    } else {
        [parts[0].0, parts[1].0, parts[2].0]
    };
    for (word, part) in words.iter().zip(order) {
        match part {
            'y' => {
                y = word.parse().ok()?;
                if word.len() <= 2 {
                    y += if y < 50 { 2000 } else { 1900 };
                }
            }
            'm' => {
                m = match word.parse() {
                    Ok(n) => n,
                    Err(_) if word.len() >= 3 && word.is_ascii() => {
                        let low = word.to_ascii_lowercase();
                        let at = MONTHS
                            .iter()
                            .position(|n| n.to_ascii_lowercase().starts_with(&low))?;
                        at as u32 + 1
                    }
                    Err(_) => return None,
                }
            }
            _ => d = word.parse().ok()?,
        }
    }
    ((1..=12).contains(&m) && (1..=9999).contains(&y) && d >= 1 && d <= days_in(y, m))
        .then_some((y, m, d))
}

/// The value to store and the text to draw for what was typed.
fn accept(
    format: &FieldFormat,
    typed: &str,
) -> std::result::Result<(String, String), FieldProblem> {
    let trimmed = typed.trim();
    if trimmed.is_empty() || *format == FieldFormat::Plain {
        let text = if *format == FieldFormat::Plain {
            typed
        } else {
            ""
        };
        return Ok((text.into(), text.into()));
    }
    let digits_only = |text: &str| -> String {
        text.chars()
            .map(western)
            .filter(char::is_ascii_digit)
            .collect()
    };
    match format {
        FieldFormat::Plain => unreachable!("handled above"),
        FieldFormat::Date(pattern) => {
            let (y, m, d) =
                read_date(pattern, trimmed).ok_or_else(|| FieldProblem::Date(pattern.clone()))?;
            let text = write_date(pattern, y, m, d);
            Ok((text.clone(), text))
        }
        FieldFormat::Digits(kind) => {
            let digits = digits_only(trimmed);
            let stray = trimmed
                .chars()
                .map(western)
                .any(|c| !c.is_ascii_digit() && !" -()+./".contains(c));
            let want = [5, 9, 10, 9][usize::from((*kind).min(3))];
            if stray || digits.len() != want && !(*kind == 2 && digits.len() == 7) {
                return Err(FieldProblem::Digits(want));
            }
            let text = match (*kind, digits.len()) {
                (1, _) => format!("{}-{}", &digits[..5], &digits[5..]),
                (2, 7) => format!("{}-{}", &digits[..3], &digits[3..]),
                (2, _) => format!("({}) {}-{}", &digits[..3], &digits[3..6], &digits[6..]),
                (3, _) => format!("{}-{}-{}", &digits[..3], &digits[3..5], &digits[5..]),
                _ => digits.clone(),
            };
            Ok((text.clone(), text))
        }
        FieldFormat::Number { .. } => {
            let value = read_number(format, trimmed).ok_or(FieldProblem::Number)?;
            let shown = show_number(format, &value);
            Ok((value, shown))
        }
    }
}

/// The same for a value from the file or an earlier entry, where a number is always written
/// with a point.
fn settled(
    format: &FieldFormat,
    stored: &str,
) -> std::result::Result<(String, String), FieldProblem> {
    let text = stored.trim();
    let digits = text.strip_prefix('-').unwrap_or(text);
    let plain = digits.contains(|c: char| c.is_ascii_digit())
        && digits.chars().all(|c| c.is_ascii_digit() || c == '.')
        && digits.matches('.').count() < 2;
    if !plain || !matches!(format, FieldFormat::Number { .. }) {
        return accept(format, stored);
    }
    let (whole, part) = digits.split_once('.').unwrap_or((digits, ""));
    let value = tidy_number(digits.len() < text.len(), whole, part);
    let shown = show_number(format, &value);
    Ok((value, shown))
}

/// A stored value the way it is typed into this field.
fn as_typed(format: &FieldFormat, stored: String) -> String {
    match format {
        FieldFormat::Number { style: 2 | 3, .. } => stored.replace('.', ","),
        _ => stored,
    }
}

fn tidy_number(negative: bool, whole: &str, part: &str) -> String {
    let whole = whole.trim_start_matches('0');
    let whole = if whole.is_empty() { "0" } else { whole };
    let part = part.trim_end_matches('0');
    let sign = if negative && !(whole == "0" && part.is_empty()) {
        "-"
    } else {
        ""
    };
    if part.is_empty() {
        format!("{sign}{whole}")
    } else {
        format!("{sign}{whole}.{part}")
    }
}

/// A plain decimal such as `-1234.5`, or `None`. Works on the digits, so nothing is rounded.
fn read_number(format: &FieldFormat, text: &str) -> Option<String> {
    let FieldFormat::Number {
        style,
        currency,
        percent,
        ..
    } = format
    else {
        return None;
    };
    let (mark, group) = if matches!(style, 2 | 3) {
        (',', '.')
    } else {
        ('.', ',')
    };
    let text: String = text
        .replace(currency.trim(), "")
        .chars()
        .map(|c| match c {
            // The Arabic signs say which is which.
            '\u{066B}' => mark,
            '\u{066C}' => group,
            _ => western(c),
        })
        .collect();
    let text = text.trim();
    let hundredths = *percent && text.ends_with('%');
    let text = text.trim_end_matches('%').trim();
    let (negative, body) = match text.strip_prefix(['-', '\u{2212}']) {
        Some(rest) => (true, rest),
        None => match text.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
            Some(rest) => (true, rest),
            None => (false, text.strip_prefix('+').unwrap_or(text)),
        },
    };
    let body: String = body
        .chars()
        .filter(|c| !matches!(c, '\'' | '\u{2019}' | ' ' | '\u{A0}' | '\u{202F}'))
        .collect();
    if !body.contains(|c: char| c.is_ascii_digit())
        || !body
            .chars()
            .all(|c| c.is_ascii_digit() || c == ',' || c == '.')
    {
        return None;
    }
    // Digits in threes after the first group, as in 1,234,567.
    let whole_of = |text: &str, sep: char| -> Option<String> {
        let mut groups = text.split(sep);
        let first = groups.next()?;
        let fits = (1..=3).contains(&first.len())
            && !first.starts_with('0')
            && first.bytes().all(|b| b.is_ascii_digit())
            && groups.all(|g| g.len() == 3 && g.bytes().all(|b| b.is_ascii_digit()));
        fits.then(|| text.replace(sep, ""))
    };
    let count = |sep: char| body.matches(sep).count();
    let split = |sep: char| {
        body.split_once(sep)
            .map(|(w, p)| (w.to_string(), p.to_string()))
    };
    let (whole, part) = match (count(mark), count(group)) {
        (0, 0) => (body.clone(), String::new()),
        (1, 0) => split(mark)?,
        // The sign that only groups here, unless what follows cannot be a group.
        (0, 1) => match whole_of(&body, group) {
            Some(whole) => (whole, String::new()),
            None => split(group)?,
        },
        (_, 0) => (whole_of(&body, mark)?, String::new()),
        (0, _) => (whole_of(&body, group)?, String::new()),
        // Both: the last one is the decimal mark, whichever the field uses.
        _ => {
            let at = body.rfind([',', '.'])?;
            let (whole, part) = (&body[..at], &body[at + 1..]);
            let sep = if body[at..].starts_with(',') {
                '.'
            } else {
                ','
            };
            (whole_of(whole, sep)?, part.to_string())
        }
    };
    if !hundredths {
        return Some(tidy_number(negative, &whole, &part));
    }
    // 25% is 0.25.
    let padded = format!("{whole:0>3}");
    let (whole, moved) = padded.split_at(padded.len() - 2);
    Some(tidy_number(negative, whole, &format!("{moved}{part}")))
}

fn show_number(format: &FieldFormat, value: &str) -> String {
    let FieldFormat::Number {
        decimals,
        style,
        currency,
        before,
        percent,
        brackets,
    } = format
    else {
        return value.into();
    };
    let (negative, body) = match value.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, value),
    };
    let (whole, part) = body.split_once('.').unwrap_or((body, ""));
    let mut digits: Vec<u8> = whole
        .bytes()
        .chain(part.bytes())
        .map(|b| b - b'0')
        .collect();
    let mut point = whole.len();
    if *percent {
        point += 2;
        if digits.len() < point {
            digits.resize(point, 0);
        }
    }
    // Round half up on the digits themselves.
    let keep = point + decimals;
    let round = digits.get(keep).is_some_and(|d| *d >= 5);
    digits.resize(keep, 0);
    if round {
        let mut i = keep;
        loop {
            if i == 0 {
                digits.insert(0, 1);
                point += 1;
                break;
            }
            i -= 1;
            if digits[i] == 9 {
                digits[i] = 0;
            } else {
                digits[i] += 1;
                break;
            }
        }
    }
    let zeros = digits[..point]
        .iter()
        .take_while(|d| **d == 0)
        .count()
        .min(point.saturating_sub(1));
    let nothing = digits.iter().all(|d| *d == 0);
    let (group, mark) = match style {
        0 => (",", "."),
        1 => ("", "."),
        2 => (".", ","),
        3 => ("", ","),
        _ => ("'", "."),
    };
    let mut out = String::new();
    for (i, d) in digits[zeros..point].iter().enumerate() {
        if i > 0 && (point - zeros - i) % 3 == 0 {
            out.push_str(group);
        }
        out.push(char::from(b'0' + d));
    }
    if *decimals > 0 {
        out.push_str(mark);
        out.extend(digits[point..].iter().map(|d| char::from(b'0' + d)));
    }
    if *percent {
        out.push('%');
    }
    let out = if *before {
        format!("{currency}{out}")
    } else {
        format!("{out}{currency}")
    };
    match (negative && !nothing, brackets) {
        (true, true) => format!("({out})"),
        (true, false) => format!("-{out}"),
        _ => out,
    }
}

// ---------------------------------------------------------------------------
// Appearance
// ---------------------------------------------------------------------------

const TIMES: [u16; 95] = [
    250, 333, 408, 500, 500, 833, 778, 180, 333, 333, 500, 564, 250, 333, 250, 278, 500, 500, 500,
    500, 500, 500, 500, 500, 500, 500, 278, 278, 564, 564, 564, 444, 921, 722, 667, 667, 722, 611,
    556, 722, 722, 333, 389, 722, 611, 889, 722, 722, 556, 722, 667, 556, 611, 722, 722, 944, 722,
    722, 611, 333, 278, 333, 469, 500, 333, 444, 500, 444, 500, 444, 333, 500, 500, 278, 278, 500,
    278, 778, 500, 500, 500, 500, 333, 389, 278, 500, 500, 722, 500, 500, 444, 480, 200, 480, 541,
];

/// The Windows Latin code of a letter.
fn latin_code(c: char) -> Option<u8> {
    const HIGH: [(char, u8); 27] = [
        ('€', 0x80),
        ('‚', 0x82),
        ('ƒ', 0x83),
        ('„', 0x84),
        ('…', 0x85),
        ('†', 0x86),
        ('‡', 0x87),
        ('ˆ', 0x88),
        ('‰', 0x89),
        ('Š', 0x8A),
        ('‹', 0x8B),
        ('Œ', 0x8C),
        ('Ž', 0x8E),
        ('‘', 0x91),
        ('’', 0x92),
        ('“', 0x93),
        ('”', 0x94),
        ('•', 0x95),
        ('–', 0x96),
        ('—', 0x97),
        ('˜', 0x98),
        ('™', 0x99),
        ('š', 0x9A),
        ('›', 0x9B),
        ('œ', 0x9C),
        ('ž', 0x9E),
        ('Ÿ', 0x9F),
    ];
    match c as u32 {
        n @ (0x20..=0x7E | 0xA0..=0xFF) => Some(n as u8),
        _ => HIGH.iter().find(|(h, _)| *h == c).map(|(_, b)| *b),
    }
}

/// One of the file's own fonts, when it can write the text.
#[derive(Clone)]
struct Simple {
    name: Vec<u8>,
    font: PdfVal,
    /// Widths by code from 32. Zero when the letter may be missing.
    widths: Vec<u16>,
}

#[derive(Clone)]
enum Face {
    Simple(Simple),
    Embedded,
}

struct Fonts<'a> {
    resources: Option<HDict<'a>>,
    bytes: &'a [u8],
    embedded: Option<TextFont>,
    plain: Option<u32>,
    /// Some letters were replaced because no font here has them.
    gaps: bool,
}

/// Font, size and colour from a default appearance string.
struct Style {
    font: Vec<u8>,
    size: f64,
    color: String,
}

fn read_style(da: &[u8]) -> Style {
    let text = String::from_utf8_lossy(da).replace('/', " /");
    let words: Vec<&str> = text.split_ascii_whitespace().collect();
    let mut style = Style {
        font: b"Helv".to_vec(),
        size: 0.0,
        color: "0 g".into(),
    };
    for (i, word) in words.iter().enumerate() {
        let need = match *word {
            "Tf" if i >= 2 => {
                if let Some(name) = words[i - 2].strip_prefix('/') {
                    style.font = name.as_bytes().to_vec();
                }
                style.size = words[i - 1]
                    .parse::<f64>()
                    .ok()
                    .filter(|s| s.is_finite())
                    .map_or(0.0, |s| s.abs().min(300.0));
                continue;
            }
            "g" => 1,
            "rg" => 3,
            "k" => 4,
            _ => continue,
        };
        if i >= need
            && words[i - need..i]
                .iter()
                .all(|w| w.parse::<f64>().is_ok_and(f64::is_finite))
        {
            style.color = words[i - need..=i].join(" ");
        }
    }
    style
}

impl<'a> Fonts<'a> {
    fn new(doc: &'a Document, bytes: &'a [u8]) -> Self {
        Self {
            resources: acro_form(doc)
                .and_then(|a| a.get::<HDict<'_>>(b"DR"))
                .and_then(|d| d.get::<HDict<'_>>(b"Font")),
            bytes,
            embedded: None,
            plain: None,
            gaps: false,
        }
    }

    fn own(&self, name: &[u8]) -> Option<Simple> {
        let fonts = self.resources.as_ref()?;
        let dict = fonts.get::<HDict<'_>>(name)?;
        let subtype = dict.get::<HName<'_>>(b"Subtype")?;
        if !matches!(subtype.as_ref(), b"Type1" | b"TrueType") {
            return None;
        }
        let base = dict.get::<HName<'_>>(b"BaseFont")?;
        let base = base.as_str();
        // A font cut down to the letters already on the page may lack the new ones.
        if base.as_bytes().get(6) == Some(&b'+') {
            return None;
        }
        let latin = match dict.get::<HName<'_>>(b"Encoding") {
            Some(n) => n.as_ref() == b"WinAnsiEncoding",
            None => dict.get::<HDict<'_>>(b"Encoding").is_some_and(|e| {
                !e.contains_key(b"Differences")
                    && e.get::<HName<'_>>(b"BaseEncoding")
                        .is_some_and(|n| n.as_ref() == b"WinAnsiEncoding")
            }),
        };
        let mut widths = vec![0u16; 224];
        if let (true, Some(list), Some(first)) = (
            latin,
            dict.get::<HArray<'_>>(b"Widths"),
            dict.get::<i32>(b"FirstChar"),
        ) {
            for (i, w) in list.iter::<f32>().take(256).enumerate() {
                let code = i as i64 + i64::from(first) - 32;
                if let Some(slot) = usize::try_from(code).ok().and_then(|c| widths.get_mut(c)) {
                    *slot = w.clamp(0.0, 4000.0) as u16;
                }
            }
        } else {
            let low = base.to_ascii_lowercase();
            let table: Vec<u16> = if low.starts_with("courier") {
                vec![600; 95]
            } else if low.starts_with("times") {
                TIMES.to_vec()
            } else if low.starts_with("helvetica") || low.starts_with("arial") {
                crate::overlay::HELVETICA_WIDTHS.to_vec()
            } else {
                return None;
            };
            widths[..95].copy_from_slice(&table);
        }
        let font = match fonts.get_raw::<HObject<'_>>(name)? {
            raw @ MaybeRef::Ref(_) => convert_maybe_ref_preserving(raw, 0, 8).ok()?,
            raw => convert_maybe_ref_preserving(raw, 0, 16).ok()?,
        };
        Some(Simple {
            name: name.to_vec(),
            font,
            widths,
        })
    }

    fn face(&mut self, style: &Style, text: &str, builder: &mut PdfBuilder) -> Result<Face> {
        let fits = |s: &Simple| {
            text.chars()
                .filter(|c| *c != '\n')
                .all(|c| latin_code(c).is_some_and(|b| s.widths[usize::from(b) - 32] > 0))
        };
        if let Some(own) = self.own(&style.font).filter(fits) {
            return Ok(Face::Simple(own));
        }
        if text.chars().all(|c| c == '\n' || matches!(c, ' '..='~')) {
            let id = match self.plain {
                Some(id) => id,
                None => {
                    let id = builder.try_add_object(PdfVal::Dict(vec![
                        (b"Type".to_vec(), PdfVal::name(b"Font")),
                        (b"Subtype".to_vec(), PdfVal::name(b"Type1")),
                        (b"BaseFont".to_vec(), PdfVal::name(b"Helvetica")),
                        (b"Encoding".to_vec(), PdfVal::name(b"WinAnsiEncoding")),
                    ]))?;
                    self.plain = Some(id);
                    id
                }
            };
            let mut widths = crate::overlay::HELVETICA_WIDTHS.to_vec();
            widths.resize(224, 0);
            return Ok(Face::Simple(Simple {
                name: b"WqHelv".to_vec(),
                font: PdfVal::obj_ref(id),
                widths,
            }));
        }
        if self.embedded.is_none() {
            self.embedded = Some(TextFont::new(builder, self.bytes)?);
        }
        Ok(Face::Embedded)
    }

    fn embedded(&mut self) -> Result<&mut TextFont> {
        self.embedded
            .as_mut()
            .ok_or_else(|| Error::InvalidPdf("no font for filled-in text".into()))
    }

    /// `text` with a question mark for each letter the font lacks. The value itself keeps
    /// every letter, and other apps are asked to draw it again.
    fn readable(&mut self, face: &Face, text: &str) -> Result<String> {
        if !matches!(face, Face::Embedded) {
            return Ok(text.into());
        }
        let font = self.embedded()?;
        let known = |line: &str| line.is_empty() || font.width(line).is_ok();
        if text.split('\n').all(known) {
            return Ok(text.into());
        }
        let out = text
            .chars()
            .map(|c| match c {
                '\n' => c,
                _ if font.width(&c.to_string()).is_ok() => c,
                _ if c.is_whitespace() || c.is_control() => ' ',
                _ => '?',
            })
            .collect();
        self.gaps = true;
        Ok(out)
    }

    /// Width in ems.
    fn width(&mut self, face: &Face, text: &str) -> Result<f64> {
        match face {
            Face::Simple(s) => Ok(text
                .chars()
                .filter_map(latin_code)
                .map(|b| f64::from(s.widths[usize::from(b) - 32]))
                .sum::<f64>()
                / 1000.0),
            Face::Embedded => self.embedded()?.width(text),
        }
    }

    fn draw(
        &mut self,
        builder: &mut PdfBuilder,
        face: &Face,
        text: &str,
        size: f64,
        x: f64,
        y: f64,
    ) -> Result<Vec<u8>> {
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        match face {
            Face::Embedded => Ok(self
                .embedded()?
                .line(builder, text, size, x, y)?
                .into_bytes()),
            Face::Simple(s) => {
                let mut out = b"BT\n/".to_vec();
                name_token(&mut out, &s.name);
                out.extend_from_slice(format!(" {size:.2} Tf\n{x:.3} {y:.3} Td\n(").as_bytes());
                for b in text.chars().filter_map(latin_code) {
                    if matches!(b, b'(' | b')' | b'\\') {
                        out.push(b'\\');
                    }
                    out.push(b);
                }
                out.extend_from_slice(b") Tj\nET\n");
                Ok(out)
            }
        }
    }

    fn resource(&mut self, face: &Face) -> Result<PdfVal> {
        let fonts = match face {
            Face::Simple(s) => PdfVal::Dict(vec![(s.name.clone(), s.font.clone())]),
            Face::Embedded => self.embedded()?.resources(),
        };
        Ok(PdfVal::Dict(vec![(b"Font".to_vec(), fonts)]))
    }

    /// Break a paragraph into lines no wider than `limit` ems.
    fn wrap(&mut self, face: &Face, text: &str, limit: f64) -> Result<Vec<String>> {
        wrap_words(text, limit, |piece| self.width(face, piece))
    }
}

fn name_token(out: &mut Vec<u8>, name: &[u8]) {
    for &b in name {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+') {
            out.push(b);
        } else {
            out.extend_from_slice(format!("#{b:02X}").as_bytes());
        }
    }
}

pub(crate) fn reads_right_to_left(text: &str) -> bool {
    text.chars()
        .any(|c| matches!(c as u32, 0x0590..=0x08FF | 0xFB1D..=0xFEFC))
}

/// Border, background and turn of a box, from its own settings.
struct Frame {
    w: f64,
    h: f64,
    border: f64,
    ops: String,
    matrix: Option<[f64; 6]>,
    mark: Option<u8>,
}

fn paint(dict: Option<&PdfVal>, key: &[u8], fill: bool) -> Option<String> {
    let PdfVal::Array(items) = dict?.dict_get(key)? else {
        return None;
    };
    let op = match (items.len(), fill) {
        (1, true) => "g",
        (1, false) => "G",
        (3, true) => "rg",
        (3, false) => "RG",
        (4, true) => "k",
        (4, false) => "K",
        _ => return None,
    };
    let mut out = String::new();
    for v in items {
        let _ = write!(out, "{:.4} ", v.as_f64()?.clamp(0.0, 1.0));
    }
    out.push_str(op);
    Some(out)
}

fn frame(widget: &HDict<'_>, rect: [f64; 4], round: bool) -> Result<Frame> {
    let convert = |key: &[u8]| {
        widget
            .get::<HDict<'_>>(key)
            .map(|d| convert_dict_preserving_refs(&d, 8, &[]))
            .transpose()
    };
    let mk = convert(b"MK")?;
    let bs = convert(b"BS")?;
    let (w, h) = (rect[2] - rect[0], rect[3] - rect[1]);
    let turn = mk
        .as_ref()
        .and_then(|m| m.dict_get(b"R"))
        .and_then(PdfVal::as_i64)
        .unwrap_or(0)
        .rem_euclid(360);
    let (w, h, matrix) = match turn {
        90 => (h, w, Some([0.0, 1.0, -1.0, 0.0, w, 0.0])),
        180 => (w, h, Some([-1.0, 0.0, 0.0, -1.0, w, h])),
        270 => (h, w, Some([0.0, -1.0, 1.0, 0.0, 0.0, h])),
        _ => (w, h, None),
    };
    let edge = paint(mk.as_ref(), b"BC", false);
    let width = bs
        .as_ref()
        .and_then(|b| b.dict_get(b"W"))
        .and_then(PdfVal::as_f64)
        .or_else(|| {
            widget
                .get::<HArray<'_>>(b"Border")
                .and_then(|a| a.iter::<f64>().nth(2))
        })
        .unwrap_or(1.0)
        .clamp(0.0, w.min(h) / 4.0);
    let border = if edge.is_some() { width } else { 0.0 };
    let under = matches!(
        bs.as_ref().and_then(|b| b.dict_get(b"S")),
        Some(PdfVal::Name(n)) if n == b"U"
    );
    let shape = |inset: f64| {
        if round {
            circle(w / 2.0, h / 2.0, w.min(h) / 2.0 - inset)
        } else {
            format!(
                "{inset:.3} {inset:.3} {:.3} {:.3} re",
                w - 2.0 * inset,
                h - 2.0 * inset
            )
        }
    };
    let mut ops = String::new();
    if let Some(fill) = paint(mk.as_ref(), b"BG", true) {
        let _ = writeln!(ops, "q {fill} {} f Q", shape(0.0));
    }
    if let Some(edge) = edge.filter(|_| border > 0.0) {
        let line = if under {
            format!("0 {0:.3} m {w:.3} {0:.3} l", border / 2.0)
        } else {
            shape(border / 2.0)
        };
        let _ = writeln!(ops, "q {edge} {border:.3} w {line} S Q");
    }
    let mark = match mk.as_ref().and_then(|m| m.dict_get(b"CA")) {
        Some(PdfVal::Str(s)) => s.first().copied(),
        _ => None,
    };
    Ok(Frame {
        w,
        h,
        border,
        ops,
        matrix,
        mark,
    })
}

fn circle(cx: f64, cy: f64, r: f64) -> String {
    let r = r.max(0.1);
    let k = r * 0.5523;
    format!(
        "{:.3} {cy:.3} m {:.3} {:.3} {:.3} {:.3} {cx:.3} {:.3} c \
         {:.3} {:.3} {:.3} {:.3} {:.3} {cy:.3} c \
         {:.3} {:.3} {:.3} {:.3} {cx:.3} {:.3} c \
         {:.3} {:.3} {:.3} {:.3} {:.3} {cy:.3} c h",
        cx + r,
        cx + r,
        cy + k,
        cx + k,
        cy + r,
        cy + r,
        cx - k,
        cy + r,
        cx - r,
        cy + k,
        cx - r,
        cx - r,
        cy - k,
        cx - k,
        cy - r,
        cy - r,
        cx + k,
        cy - r,
        cx + r,
        cy - k,
        cx + r,
    )
}

fn form_stream(f: &Frame, resources: PdfVal, data: Vec<u8>) -> PdfVal {
    let mut dict = vec![
        (b"Type".to_vec(), PdfVal::name(b"XObject")),
        (b"Subtype".to_vec(), PdfVal::name(b"Form")),
        (b"BBox".to_vec(), PdfVal::rect(0.0, 0.0, f.w, f.h)),
        (b"Resources".to_vec(), resources),
    ];
    if let Some(m) = f.matrix {
        dict.push((
            b"Matrix".to_vec(),
            PdfVal::Array(m.into_iter().map(PdfVal::Real).collect()),
        ));
    }
    PdfVal::Stream { dict, data }
}

fn button_appearance(f: &Frame, kind: FieldKind, style: &Style, on: bool) -> PdfVal {
    let mut ops = f.ops.clone();
    if on {
        let mark = f
            .mark
            .unwrap_or(if kind == FieldKind::Radio { b'l' } else { b'4' });
        let side = (f.w.min(f.h) - 2.0 * f.border).max(1.0);
        let (x, y) = ((f.w - side) / 2.0, (f.h - side) / 2.0);
        let at = |points: &[(f64, f64)]| {
            let mut out = String::new();
            for (i, (u, v)) in points.iter().enumerate() {
                let _ = write!(
                    out,
                    "{:.3} {:.3} {} ",
                    x + u * side,
                    y + v * side,
                    if i == 0 { "m" } else { "l" }
                );
            }
            out + "h f"
        };
        let shape = match mark {
            b'l' => circle(f.w / 2.0, f.h / 2.0, side * 0.27) + " f",
            b'n' => at(&[(0.25, 0.25), (0.75, 0.25), (0.75, 0.75), (0.25, 0.75)]),
            b'u' => at(&[(0.5, 0.18), (0.82, 0.5), (0.5, 0.82), (0.18, 0.5)]),
            b'8' => at(&[
                (0.5, 0.42),
                (0.74, 0.18),
                (0.82, 0.26),
                (0.58, 0.5),
                (0.82, 0.74),
                (0.74, 0.82),
                (0.5, 0.58),
                (0.26, 0.82),
                (0.18, 0.74),
                (0.42, 0.5),
                (0.18, 0.26),
                (0.26, 0.18),
            ]),
            _ => at(&[
                (0.16, 0.5),
                (0.26, 0.6),
                (0.42, 0.42),
                (0.76, 0.82),
                (0.86, 0.73),
                (0.43, 0.22),
            ]),
        };
        let _ = writeln!(ops, "q {} {shape} Q", style.color);
    }
    form_stream(f, PdfVal::Dict(Vec::new()), ops.into_bytes())
}

const PAD: f64 = 2.0;

fn text_appearance(
    f: &Frame,
    field: &RawField,
    style: &Style,
    text: &str,
    fonts: &mut Fonts<'_>,
    builder: &mut PdfBuilder,
) -> Result<PdfVal> {
    let face = fonts.face(style, text, builder)?;
    let text = &fonts.readable(&face, text)?;
    let pad = f.border * 2.0 + if f.border > 0.0 { 0.0 } else { PAD };
    let (iw, ih) = ((f.w - 2.0 * pad).max(1.0), (f.h - 2.0 * f.border).max(1.0));
    let align = field
        .align
        .unwrap_or(if reads_right_to_left(text) { 2 } else { 0 });
    let start = |width: f64| match align {
        1 => pad + (iw - width) / 2.0,
        2 => pad + iw - width,
        _ => pad,
    };
    let step = if matches!(face, Face::Embedded) {
        1.45
    } else {
        1.16
    };
    let mut body = Vec::new();
    let comb = field
        .max_len
        .filter(|_| field.flags & COMB != 0 && field.flags & MULTILINE == 0);
    if let Some(cells) = comb {
        let cell = f.w / cells as f64;
        let size = if style.size > 0.0 {
            style.size
        } else {
            (ih / 1.35).min(cell * 1.4).max(4.0)
        };
        let back = reads_right_to_left(text);
        let count = text.chars().count().min(cells);
        for (i, c) in text.chars().take(cells).enumerate() {
            let slot = match (back, align) {
                (true, _) => cells - 1 - i,
                (false, 2) => cells - count + i,
                _ => i,
            };
            let c = c.to_string();
            let wide = fonts.width(&face, &c)? * size;
            let x = cell * slot as f64 + (cell - wide) / 2.0;
            body.extend(fonts.draw(builder, &face, &c, size, x, f.h / 2.0 - size * 0.27)?);
        }
    } else if field.flags & MULTILINE != 0 && field.kind == FieldKind::Text {
        let mut size = if style.size > 0.0 { style.size } else { 12.0 };
        let mut lines = fonts.wrap(&face, text, iw / size)?;
        while style.size <= 0.0 && size > 4.0 && lines.len() as f64 * size * step > ih - PAD {
            size = (size * 0.92).max(4.0);
            lines = fonts.wrap(&face, text, iw / size)?;
        }
        let mut y = f.h - f.border - PAD - size * (step * 0.5 + 0.35);
        for line in &lines {
            if y < -size {
                break;
            }
            let wide = fonts.width(&face, line)? * size;
            body.extend(fonts.draw(builder, &face, line, size, start(wide), y)?);
            y -= size * step;
        }
    } else {
        let line = text.replace('\n', " ");
        let em = fonts.width(&face, &line)?;
        let size = if style.size > 0.0 {
            style.size
        } else {
            (ih / (step + 0.19)).min(iw / em.max(0.01)).max(4.0)
        };
        body.extend(fonts.draw(
            builder,
            &face,
            &line,
            size,
            start(em * size),
            f.h / 2.0 - size * 0.27,
        )?);
    }
    let mut data = f.ops.clone().into_bytes();
    data.extend_from_slice(b"/Tx BMC\nq\n");
    data.extend_from_slice(
        format!(
            "{0:.3} {0:.3} {1:.3} {2:.3} re W n\n{3}\n",
            f.border,
            f.w - 2.0 * f.border,
            f.h - 2.0 * f.border,
            style.color
        )
        .as_bytes(),
    );
    data.extend(body);
    data.extend_from_slice(b"Q\nEMC\n");
    let resources = fonts.resource(&face)?;
    Ok(form_stream(f, resources, data))
}

/// Draw a list, and say which option is at its top.
fn list_appearance(
    f: &Frame,
    field: &RawField,
    style: &Style,
    items: &[usize],
    fonts: &mut Fonts<'_>,
    builder: &mut PdfBuilder,
) -> Result<(PdfVal, usize)> {
    let size = if style.size > 0.0 { style.size } else { 12.0 };
    let all: String = field.options.iter().map(|(_, s)| s.as_str()).collect();
    let face = fonts.face(style, &all, builder)?;
    let row = size
        * if matches!(face, Face::Embedded) {
            1.45
        } else {
            1.16
        };
    let pad = f.border * 2.0 + if f.border > 0.0 { 0.0 } else { PAD };
    let rows = ((f.h - 2.0 * f.border) / row).floor().max(1.0) as usize;
    let mut top = field.top.min(field.options.len().saturating_sub(rows));
    if let Some(&first) = items.first() {
        if first < top || first >= top + rows {
            top = first.min(field.options.len().saturating_sub(rows));
        }
    }
    let mut data = f.ops.clone().into_bytes();
    data.extend_from_slice(b"/Tx BMC\nq\n");
    data.extend_from_slice(
        format!(
            "{0:.3} {0:.3} {1:.3} {2:.3} re W n\n",
            f.border,
            f.w - 2.0 * f.border,
            f.h - 2.0 * f.border
        )
        .as_bytes(),
    );
    let mut y = f.h - f.border;
    for (i, (_, shown)) in field.options.iter().enumerate().skip(top).take(rows + 1) {
        y -= row;
        if items.contains(&i) {
            data.extend_from_slice(
                format!(
                    "0.6 0.7569 0.8549 rg {:.3} {y:.3} {:.3} {row:.3} re f\n",
                    f.border,
                    f.w - 2.0 * f.border
                )
                .as_bytes(),
            );
        }
        let shown = &fonts.readable(&face, shown)?;
        let wide = fonts.width(&face, shown)? * size;
        let align = field
            .align
            .unwrap_or(if reads_right_to_left(shown) { 2 } else { 0 });
        let x = match align {
            1 => (f.w - wide) / 2.0,
            2 => f.w - pad - wide,
            _ => pad,
        };
        data.extend_from_slice(style.color.as_bytes());
        data.push(b'\n');
        data.extend(fonts.draw(builder, &face, shown, size, x, y + row / 2.0 - size * 0.27)?);
    }
    data.extend_from_slice(b"Q\nEMC\n");
    let resources = fonts.resource(&face)?;
    Ok((form_stream(f, resources, data), top))
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

/// Values entered into the fields of each source document, and the font to draw them with.
#[derive(Debug, Clone, Default)]
pub(crate) struct Entries {
    /// Incremental revisions relative to the unchanged source. Snapshots share the bytes.
    pub(crate) designs: BTreeMap<usize, Arc<[u8]>>,
    values: BTreeMap<(usize, usize), FieldValue>,
    font: Option<Arc<[u8]>>,
}

impl Entries {
    pub(crate) fn is_empty(&self) -> bool {
        self.values.is_empty() && self.designs.is_empty()
    }

    pub(crate) fn sources(&self) -> impl Iterator<Item = usize> + '_ {
        self.values
            .keys()
            .map(|k| k.0)
            .chain(self.designs.keys().copied())
    }
}

packed!(enum FieldValue { 0: Text { 0: text }, 1: On { 0: widget }, 2: Items { 0: options } });
packed!(struct Entries { values, font, designs since 4 });

/// Write the entered values of `source` into the objects of one revision.
pub(crate) fn write_entries(
    doc: &Document,
    source: usize,
    entries: &Entries,
    builder: &mut PdfBuilder,
    updates: &mut BTreeMap<u32, PdfVal>,
    gens: &mut HashMap<u32, u16>,
) -> Result<()> {
    let mut mine = entries
        .values
        .range((source, 0)..=(source, usize::MAX))
        .peekable();
    if mine.peek().is_none() {
        return Ok(());
    }
    let limits = doc.limits();
    let xref = doc.raw_pdf().xref();
    let raw = |id: ObjId| -> Result<HDict<'_>> {
        xref.get::<HDict<'_>>(ObjectIdentifier::new(id.0, i32::from(id.1)))
            .ok_or_else(|| Error::InvalidPdf("form field cannot be read".into()))
    };
    let load = |updates: &mut BTreeMap<u32, PdfVal>, id: ObjId| -> Result<PdfVal> {
        match updates.remove(&id.0) {
            Some(v) => Ok(v),
            None => convert_dict_preserving_refs(&raw(id)?, limits.max_depth, &[]),
        }
    };
    let form = read_form(doc);
    let bytes = entries.font.clone().unwrap_or_default();
    let mut fonts = Fonts::new(doc, &bytes);

    for (&(_, index), value) in mine {
        let field = form
            .get(index)
            .ok_or_else(|| Error::InvalidPdf("form field is no longer there".into()))?;
        let style = read_style(&field.da);
        let state = match value {
            FieldValue::On(on) => Some(
                on.and_then(|i| field.widgets.get(i))
                    .map_or(b"Off".to_vec(), |w| w.on.clone()),
            ),
            _ => None,
        };
        let (stored, drawn) = match value {
            FieldValue::Text(t) => match settled(&field.format, t) {
                Ok(pair) => pair,
                // Already checked when it was entered.
                Err(_) => (t.clone(), t.clone()),
            },
            _ => (String::new(), String::new()),
        };
        let mut top = None;
        for (place, w) in field.widgets.iter().enumerate() {
            let source_dict = raw(w.id)?;
            let look = frame(&source_dict, w.rect, field.kind == FieldKind::Radio)?;
            let mut dict = load(updates, w.id)?;
            match value {
                FieldValue::On(on) => {
                    let together = field.kind == FieldKind::CheckBox || field.flags & UNISON != 0;
                    let lit = if together {
                        state.as_deref() == Some(w.on.as_slice())
                    } else {
                        *on == Some(place)
                    };
                    if on_state(&source_dict).is_none() {
                        let yes = builder
                            .try_add_object(button_appearance(&look, field.kind, &style, true))?;
                        let no = builder
                            .try_add_object(button_appearance(&look, field.kind, &style, false))?;
                        dict.dict_set(
                            b"AP",
                            PdfVal::Dict(vec![(
                                b"N".to_vec(),
                                PdfVal::Dict(vec![
                                    (w.on.clone(), PdfVal::obj_ref(yes)),
                                    (b"Off".to_vec(), PdfVal::obj_ref(no)),
                                ]),
                            )]),
                        );
                    }
                    dict.dict_set(
                        b"AS",
                        PdfVal::Name(if lit { w.on.clone() } else { b"Off".to_vec() }),
                    );
                }
                FieldValue::Text(_) | FieldValue::Items(_) => {
                    let ap = if let FieldValue::Items(items) = value {
                        let (ap, first) =
                            list_appearance(&look, field, &style, items, &mut fonts, builder)?;
                        top = Some(first);
                        ap
                    } else {
                        text_appearance(&look, field, &style, &drawn, &mut fonts, builder)?
                    };
                    let ap = builder.try_add_object(ap)?;
                    dict.dict_set(
                        b"AP",
                        PdfVal::Dict(vec![(b"N".to_vec(), PdfVal::obj_ref(ap))]),
                    );
                    dict.dict_remove(b"AS");
                }
            }
            gens.entry(w.id.0).or_insert(w.id.1);
            updates.insert(w.id.0, dict);
        }
        for &id in &field.ids {
            let mut dict = load(updates, id)?;
            // The formatted twin would otherwise still hold the old value.
            dict.dict_remove(b"RV");
            match value {
                FieldValue::On(_) => {
                    dict.dict_set(b"V", PdfVal::Name(state.clone().unwrap_or_default()));
                }
                FieldValue::Text(_) => {
                    let choice = field
                        .options
                        .iter()
                        .position(|(_, shown)| *shown == stored)
                        .filter(|_| field.kind == FieldKind::Combo);
                    dict.dict_remove(b"I");
                    dict.dict_set(
                        b"V",
                        match choice.map(|i| &field.options[i].0) {
                            Some(v @ PdfVal::Str(_)) => v.clone(),
                            _ => PdfVal::text_str(&stored),
                        },
                    );
                }
                FieldValue::Items(items) => {
                    let mut values: Vec<PdfVal> = items
                        .iter()
                        .filter_map(|i| field.options.get(*i))
                        .map(|(v, _)| v.clone())
                        .collect();
                    dict.dict_set(
                        b"I",
                        PdfVal::Array(items.iter().map(|i| PdfVal::Int(*i as i64)).collect()),
                    );
                    if let Some(top) = top {
                        dict.dict_set(b"TI", PdfVal::Int(top as i64));
                    }
                    match values.len() {
                        0 => {
                            dict.dict_set(b"V", PdfVal::Null);
                            dict.dict_remove(b"I");
                        }
                        1 => dict.dict_set(b"V", values.remove(0)),
                        _ => dict.dict_set(b"V", PdfVal::Array(values)),
                    }
                }
            }
            gens.entry(id.0).or_insert(id.1);
            updates.insert(id.0, dict);
        }
    }
    let gaps = fonts.gaps;
    if let Some(font) = fonts.embedded.take() {
        font.finish(builder)?;
    }

    // Adobe's second copy of the form would still show the old values. Letters missing here
    // are drawn by apps that have them.
    let root = xref.root_id();
    let Some(catalog) = xref.get::<HDict<'_>>(root) else {
        return Ok(());
    };
    let Some(acro) = catalog
        .get::<HDict<'_>>(b"AcroForm")
        .filter(|a| gaps || a.contains_key(b"XFA"))
    else {
        return Ok(());
    };
    let mut trimmed = convert_dict_preserving_refs(&acro, limits.max_depth, &[b"XFA"])?;
    trimmed.dict_remove(b"XFA");
    if gaps {
        trimmed.dict_set(b"NeedAppearances", PdfVal::Bool(true));
    }
    let target = catalog.get_ref(b"AcroForm").map(ObjectIdentifier::from);
    match target.and_then(obj_id) {
        Some(id) => {
            gens.entry(id.0).or_insert(id.1);
            updates.insert(id.0, trimmed);
        }
        None => {
            let id = obj_id(root)
                .ok_or_else(|| Error::InvalidPdf("catalog cannot be changed".into()))?;
            let mut dict = load(updates, id)?;
            dict.dict_set(b"AcroForm", trimmed);
            gens.entry(id.0).or_insert(id.1);
            updates.insert(id.0, dict);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Session operations
// ---------------------------------------------------------------------------

/// Put boxes in reading order: rows from the top, each from the side the document starts at.
fn by_rows(boxes: &mut [((usize, usize), Rect)], right_to_left: bool) {
    boxes.sort_by(|a, b| a.1.y.total_cmp(&b.1.y));
    let mut start = 0;
    while start < boxes.len() {
        let first = boxes[start].1;
        let middle = first.y + first.h / 2.0;
        let end = start
            + boxes[start..]
                .iter()
                .take_while(|(_, r)| r.y < middle)
                .count()
                .max(1);
        boxes[start..end].sort_by(|a, b| {
            let order = a.1.x.total_cmp(&b.1.x);
            if right_to_left {
                order.reverse()
            } else {
                order
            }
        });
        start = end;
    }
}

impl EditSession {
    /// Whether values were entered in a form that has Adobe's second copy of them. Saving drops
    /// that copy.
    pub fn drops_second_copy(&self) -> bool {
        let filled: Vec<usize> = self.current.marks.entries.sources().collect();
        self.active_source_indices()
            .into_iter()
            .filter(|source| filled.contains(source))
            .any(|source| acro_form(&self.sources[source]).is_some_and(|a| a.contains_key(b"XFA")))
    }

    /// Every field of the edited document, with its current value.
    pub fn form(&self) -> Form {
        let mut out = Form::default();
        for source in self.active_source_indices() {
            let Ok(document) = self.form_source(source) else {
                continue;
            };
            let doc = document.as_ref();
            let raw = read_form(doc);
            if let Some(acro) = acro_form(doc).filter(|a| a.contains_key(b"XFA")) {
                let xref = doc.raw_pdf().xref();
                let shell = xref
                    .get::<HDict<'_>>(xref.root_id())
                    .and_then(|c| c.get::<bool>(b"NeedsRendering"))
                    .unwrap_or(false);
                let bare = acro
                    .get::<HArray<'_>>(b"Fields")
                    .is_none_or(|f| f.raw_iter().next().is_none());
                if shell || bare {
                    out.adobe_only = true;
                    continue;
                }
                out.second_copy = true;
            }
            let base = out.fields.len();
            /// A box of a field, by the position of both, and where it is on its page.
            type Place = ((usize, usize), Rect);
            let mut places: BTreeMap<usize, Vec<Place>> = BTreeMap::new();
            // The first place each source page is shown.
            let mut shown: HashMap<usize, usize> = HashMap::new();
            for index in 0..self.current.pages.len() {
                if let Ok(Some((s, page))) = self.mark_target(index) {
                    if s == source {
                        shown.entry(page).or_insert(index);
                    }
                }
            }
            let totals = calculate::totals(&raw, &self.current.marks.entries, source);
            for (index, f) in raw.into_iter().enumerate() {
                let value = self
                    .current
                    .marks
                    .entries
                    .values
                    .get(&(source, index))
                    .unwrap_or(&f.value);
                let at = out.fields.len();
                let mut names: HashMap<&[u8], usize> = HashMap::new();
                let together = f.kind == FieldKind::CheckBox
                    || f.kind == FieldKind::Radio && f.flags & UNISON != 0;
                let widgets: Vec<FormWidget> = f
                    .widgets
                    .iter()
                    .enumerate()
                    .map(|(i, w)| {
                        let [x0, y0, x1, y1] = w.rect;
                        FormWidget {
                            page: shown.get(&w.page).copied().filter(|_| !w.hidden),
                            quad: [x0, y1, x1, y1, x0, y0, x1, y0],
                            twin: if together {
                                *names.entry(&w.on).or_insert(i)
                            } else {
                                i
                            },
                            option: if f.kind == FieldKind::Radio {
                                w.option()
                            } else {
                                String::new()
                            },
                        }
                    })
                    .collect();
                for (i, (w, raw)) in widgets.iter().zip(&f.widgets).enumerate() {
                    if w.page.is_some() && !f.read_only {
                        if let Ok(r) = doc.quad_display(raw.page, &w.quad) {
                            places.entry(raw.page).or_default().push(((at, i), r));
                        }
                    }
                }
                if f.scripted || f.calculated && totals[index].is_none() {
                    out.scripted += 1;
                    out.review.push(if f.name.starts_with('\0') {
                        f.label.clone()
                    } else {
                        f.name.clone()
                    });
                }
                out.fields.push(FormField {
                    id: FieldId {
                        source,
                        field: index,
                    },
                    kind: f.kind,
                    label: f.label,
                    described: f.described,
                    text: match value {
                        FieldValue::Text(t) => match settled(&f.format, t) {
                            Ok((stored, _)) => as_typed(&f.format, stored),
                            Err(_) => t.clone(),
                        },
                        _ => String::new(),
                    },
                    on: match value {
                        FieldValue::On(on) => *on,
                        _ => None,
                    },
                    items: match value {
                        FieldValue::Items(items) => items.clone(),
                        _ => Vec::new(),
                    },
                    options: f.options.iter().map(|(_, s)| s.clone()).collect(),
                    required: f.flags & REQUIRED != 0 && !f.read_only,
                    read_only: f.read_only,
                    multiline: f.kind == FieldKind::Text && f.flags & MULTILINE != 0,
                    multiple: f.kind == FieldKind::List && f.flags & MULTIPLE != 0,
                    editable: f.kind == FieldKind::Combo && f.flags & EDIT != 0,
                    max_len: f.max_len,
                    font_size: read_style(&f.da).size as f32,
                    format: f.format,
                    widgets,
                });
            }
            let right_to_left = {
                let xref = doc.raw_pdf().xref();
                xref.get::<HDict<'_>>(xref.root_id())
                    .and_then(|c| c.get::<HDict<'_>>(b"ViewerPreferences"))
                    .and_then(|v| v.get::<HName<'_>>(b"Direction"))
                    .is_some_and(|n| n.as_ref() == b"R2L")
            };
            for (page, mut boxes) in places {
                let tabs = doc.raw_pdf().pages()[page].raw().get::<HName<'_>>(b"Tabs");
                if tabs.is_some_and(|t| t.as_ref() == b"R") {
                    by_rows(&mut boxes, right_to_left);
                }
                out.order.extend(boxes.into_iter().map(|(place, _)| place));
            }
            debug_assert!(out.fields.len() >= base);
        }
        let page_of = |&(f, w): &(usize, usize)| out.fields[f].widgets[w].page;
        let mut order = std::mem::take(&mut out.order);
        order.sort_by_key(page_of);
        out.order = order;
        out
    }

    /// What filling in the form would mean for the file.
    pub fn fill_notice(&self) -> EditNotice {
        match self.comment_notice() {
            // Filling in is what these levels allow, but it changes what others signed since.
            EditNotice::Certified(2 | 3) => {
                let signed = self.sources[0]
                    .security_report()
                    .signatures
                    .iter()
                    .filter(|s| s.contents_len > 0)
                    .count();
                if signed > 1 {
                    EditNotice::Signed
                } else {
                    EditNotice::Free
                }
            }
            other => other,
        }
    }

    /// What saving the changes made so far does to the file's signatures.
    pub fn save_notice(&self, compact: bool) -> EditNotice {
        if !compact && self.pages_untouched() && self.current.marks.only_entries() {
            self.fill_notice()
        } else {
            self.comment_notice()
        }
    }

    /// The value to keep for a field, `None` when it has it already, or what is wrong with it.
    fn prepare(
        &self,
        id: FieldId,
        value: FieldValue,
        font: &[u8],
    ) -> Result<std::result::Result<Option<FieldValue>, FieldProblem>> {
        let gone = || Error::InvalidPdf("that field no longer exists".into());
        let form = read_form(self.form_source(id.source)?.as_ref());
        let field = form.get(id.field).ok_or_else(gone)?;
        self.prepare_field(id, field, value, font, false)
    }

    fn prepare_field(
        &self,
        id: FieldId,
        field: &RawField,
        value: FieldValue,
        font: &[u8],
        imported: bool,
    ) -> Result<std::result::Result<Option<FieldValue>, FieldProblem>> {
        if field.read_only {
            return Ok(Err(FieldProblem::ReadOnly));
        }
        let old = self
            .current
            .marks
            .entries
            .values
            .get(&(id.source, id.field))
            .unwrap_or(&field.value);
        let mut value = match clean_value(field, value) {
            Ok(v) => v,
            Err(problem) => return Ok(Err(problem)),
        };
        if *old == value && field.format == FieldFormat::Plain {
            return Ok(Ok(None));
        }
        if let FieldValue::Text(t) = &mut value {
            let validated = if imported {
                settled(&field.format, t)
            } else {
                accept(&field.format, t)
            };
            let (stored, drawn) = match validated {
                Ok(pair) => pair,
                Err(problem) => return Ok(Err(problem)),
            };
            // The author's own choices are always taken.
            let listed = field.options.iter().any(|(_, shown)| shown == t);
            if let Some(c) = missing_letter(font, &drawn)?.filter(|_| !listed) {
                return Ok(Err(FieldProblem::Letter(c)));
            }
            *t = stored;
        }
        Ok(Ok((*old != value).then_some(value)))
    }

    /// Whether [`EditSession::fill_field`] would take this value.
    pub fn check_field(
        &self,
        id: FieldId,
        value: &FieldValue,
        font: &Arc<[u8]>,
    ) -> Result<std::result::Result<(), FieldProblem>> {
        Ok(self.prepare(id, value.clone(), font)?.map(|_| ()))
    }

    /// Put `value` into a field, drawn with `font` where the file's own fonts lack letters.
    /// Returns whether anything changed.
    pub fn fill_field(
        &mut self,
        id: FieldId,
        value: FieldValue,
        font: &Arc<[u8]>,
    ) -> Result<std::result::Result<bool, FieldProblem>> {
        let value = match self.prepare(id, value, font)? {
            Ok(Some(value)) => value,
            Ok(None) => return Ok(Ok(false)),
            Err(problem) => return Ok(Err(problem)),
        };
        self.ensure_markable(id.source)?;
        let fields = read_form(self.form_source(id.source)?.as_ref());
        self.push_undo_checkpoint();
        let entries = &mut Arc::make_mut(&mut self.current.marks).entries;
        entries.font = Some(Arc::clone(font));
        entries.values.insert((id.source, id.field), value);
        calculate::update(&fields, entries, id.source);
        Ok(Ok(true))
    }

    /// Put every field back to its starting value as one undoable step.
    pub fn clear_form(&mut self, font: &Arc<[u8]>) -> Result<bool> {
        let mut changes = Vec::new();
        for source in self.active_source_indices() {
            for (index, f) in read_form(self.form_source(source)?.as_ref())
                .into_iter()
                .enumerate()
            {
                let key = (source, index);
                let now = self
                    .current
                    .marks
                    .entries
                    .values
                    .get(&key)
                    .unwrap_or(&f.value);
                if !f.read_only && *now != f.default {
                    changes.push((key, f.default));
                }
            }
        }
        if changes.is_empty() {
            return Ok(false);
        }
        let mut affected = Vec::new();
        for source in changes
            .iter()
            .map(|c| c.0 .0)
            .collect::<std::collections::BTreeSet<_>>()
        {
            self.ensure_markable(source)?;
            affected.push((source, read_form(self.form_source(source)?.as_ref())));
        }
        self.push_undo_checkpoint();
        let entries = &mut Arc::make_mut(&mut self.current.marks).entries;
        entries.font = Some(Arc::clone(font));
        entries.values.extend(changes);
        for (source, fields) in affected {
            calculate::update(&fields, entries, source);
        }
        Ok(true)
    }
}

fn clean_value(
    field: &RawField,
    value: FieldValue,
) -> std::result::Result<FieldValue, FieldProblem> {
    let buttons = matches!(field.kind, FieldKind::CheckBox | FieldKind::Radio);
    Ok(match value {
        FieldValue::Text(t) => {
            if buttons || field.kind == FieldKind::List {
                return Err(FieldProblem::ReadOnly);
            }
            let many = field.kind == FieldKind::Text && field.flags & MULTILINE != 0;
            let most = field.max_len.unwrap_or(MAX_FIELD_TEXT).min(MAX_FIELD_TEXT);
            let text: String = unix_lines(&t)
                .chars()
                .map(|c| if c == '\t' || c == '\n' && !many { ' ' } else { c })
                .filter(|c| *c == '\n' || !c.is_control())
                // Direction marks have no shape of their own.
                .filter(|c| !matches!(*c as u32, 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2069 | 0xFEFF))
                .collect();
            if text.chars().nth(most).is_some() {
                return Err(FieldProblem::TooLong(most));
            }
            if field.kind == FieldKind::Combo
                && field.flags & EDIT == 0
                && !text.is_empty()
                && !field.options.iter().any(|(_, s)| *s == text)
            {
                return Err(FieldProblem::ReadOnly);
            }
            FieldValue::Text(text)
        }
        FieldValue::On(on) => {
            let on = on.filter(|i| *i < field.widgets.len());
            if !buttons
                || on.is_none() && field.kind == FieldKind::Radio && field.flags & NO_OFF != 0
            {
                return Err(FieldProblem::ReadOnly);
            }
            FieldValue::On(on)
        }
        FieldValue::Items(mut items) => {
            if field.kind != FieldKind::List {
                return Err(FieldProblem::ReadOnly);
            }
            items.retain(|i| *i < field.options.len());
            items.sort_unstable();
            items.dedup();
            if field.flags & MULTIPLE == 0 {
                items.truncate(1);
            }
            FieldValue::Items(items)
        }
    })
}

/// The first letter that cannot be drawn.
pub(crate) fn missing_letter(font: &[u8], text: &str) -> Result<Option<char>> {
    if text.chars().all(|c| c == '\n' || matches!(c, ' '..='~')) {
        return Ok(None);
    }
    Ok(Ruler::new(font)?.lacking(text).first().copied())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn number(js: &str) -> FieldFormat {
        known_format(js).unwrap()
    }

    #[test]
    fn standard_formats_are_read_without_running_anything() {
        assert_eq!(
            known_format("AFDate_FormatEx(\"dd/mm/yyyy\");"),
            Some(FieldFormat::Date("dd/mm/yyyy".into()))
        );
        assert_eq!(known_format("AFDate_FormatEx(\"HH:MM\")"), None);
        assert_eq!(known_format("AFNumber_Format(2,0,0,0,\"\",f());"), None);
        assert_eq!(
            known_format("app.alert(1);AFDate_FormatEx(\"dd/mm/yyyy\")"),
            None
        );
        assert_eq!(
            known_format("AFSpecial_Format(2)"),
            Some(FieldFormat::Digits(2))
        );
    }

    #[test]
    fn dates_are_understood_however_they_are_typed() {
        for typed in ["5/3/2027", "05-03-2027", "5 3 27", "2027-03-05", "٥/٣/٢٠٢٧"] {
            assert_eq!(
                read_date("dd/mm/yyyy", typed),
                Some((2027, 3, 5)),
                "{typed}"
            );
        }
        assert_eq!(read_date("mmm d, yyyy", "march 5 2027"), Some((2027, 3, 5)));
        for wrong in ["31/2/2027", "1/13/2027", "today", "", "1/1"] {
            assert_eq!(read_date("dd/mm/yyyy", wrong), None, "{wrong}");
        }
        assert_eq!(write_date("dd/mm/yyyy", 2027, 3, 5), "05/03/2027");
        assert_eq!(write_date("mmm d, yyyy", 2027, 3, 5), "Mar 5, 2027");
    }

    #[test]
    fn numbers_keep_every_digit() {
        let money = number("AFNumber_Format(2, 0, 0, 0, \"$\", true);");
        assert_eq!(
            accept(&money, "1234567.005"),
            Ok(("1234567.005".into(), "$1,234,567.01".into()))
        );
        assert_eq!(accept(&money, "-٣٫٥"), Ok(("-3.5".into(), "-$3.50".into())));
        assert_eq!(
            accept(&money, "$1,000"),
            Ok(("1000".into(), "$1,000.00".into()))
        );
        assert_eq!(
            accept(&money, "9.999"),
            Ok(("9.999".into(), "$10.00".into()))
        );
        assert_eq!(
            accept(&money, "-0.001"),
            Ok(("-0.001".into(), "$0.00".into()))
        );
        assert_eq!(accept(&money, "ten"), Err(FieldProblem::Number));
        let comma = number("AFNumber_Format(1, 2, 2, 0, \"\", true)");
        assert_eq!(
            accept(&comma, "-1.234,56"),
            Ok(("-1234.56".into(), "(1.234,6)".into()))
        );
        // Reading back what was stored gives the same value.
        assert_eq!(
            accept(&comma, "-1234.56"),
            Ok(("-1234.56".into(), "(1.234,6)".into()))
        );
        // A sign the field does not use for this is read the only way it makes sense.
        let stored = |format: &FieldFormat, typed: &str| accept(format, typed).map(|p| p.0).ok();
        assert_eq!(stored(&money, "1,5").as_deref(), Some("1.5"));
        assert_eq!(stored(&money, "1,500").as_deref(), Some("1500"));
        assert_eq!(stored(&money, "1.234.567,8").as_deref(), Some("1234567.8"));
        assert_eq!(stored(&money, "1,23,4"), None);
        assert_eq!(stored(&money, "1.2.3"), None);
        assert_eq!(stored(&comma, "1.234").as_deref(), Some("1234"));
        assert_eq!(stored(&comma, "1,5").as_deref(), Some("1.5"));
        assert_eq!(stored(&comma, "1.5").as_deref(), Some("1.5"));
        assert_eq!(stored(&comma, "٣٫٥٠١").as_deref(), Some("3.501"));
        // In the file a point is a decimal mark, and typing shows the field's own.
        assert_eq!(settled(&comma, "1.234").unwrap().0, "1.234");
        assert_eq!(as_typed(&comma, "1.234".into()), "1,234");
        assert_eq!(stored(&comma, "1,234").as_deref(), Some("1.234"));
        let percent = number("AFPercent_Format(1, 0)");
        assert_eq!(
            accept(&percent, "25.5%"),
            Ok(("0.255".into(), "25.5%".into()))
        );
        assert_eq!(
            accept(&percent, "0.255"),
            Ok(("0.255".into(), "25.5%".into()))
        );
        assert_eq!(accept(&percent, "2"), Ok(("2".into(), "200.0%".into())));
    }

    #[test]
    fn digit_groups_are_checked_and_written() {
        assert_eq!(
            accept(&FieldFormat::Digits(2), "555 123 4567"),
            Ok(("(555) 123-4567".into(), "(555) 123-4567".into()))
        );
        assert_eq!(
            accept(&FieldFormat::Digits(0), "123"),
            Err(FieldProblem::Digits(5))
        );
        assert_eq!(
            accept(&FieldFormat::Digits(0), "x12345"),
            Err(FieldProblem::Digits(5))
        );
    }

    #[test]
    fn default_appearances_give_font_size_and_colour() {
        let s = read_style(b"0.2 0 1 rg/F1 9.5 Tf");
        assert_eq!(
            (s.font.as_slice(), s.size, s.color.as_str()),
            (&b"F1"[..], 9.5, "0.2 0 1 rg")
        );
        let s = read_style(b"nonsense Tf rg");
        assert_eq!(
            (s.font.as_slice(), s.size, s.color.as_str()),
            (&b"Helv"[..], 0.0, "0 g")
        );
    }

    #[test]
    fn rows_run_from_the_side_the_document_starts_at() {
        let at = |i, x, y| {
            (
                (i, 0),
                Rect {
                    x,
                    y,
                    w: 50.0,
                    h: 12.0,
                },
            )
        };
        let mut boxes = [at(0, 200.0, 12.0), at(1, 10.0, 10.0), at(2, 10.0, 40.0)];
        by_rows(&mut boxes, false);
        assert_eq!(boxes.map(|b| b.0 .0), [1, 0, 2]);
        by_rows(&mut boxes, true);
        assert_eq!(boxes.map(|b| b.0 .0), [0, 1, 2]);
    }
}
