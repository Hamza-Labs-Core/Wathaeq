// SPDX-License-Identifier: MPL-2.0
//! Script-free AcroForm fields: their names in groups, their boxes and what they ask for.
use super::*;
use crate::marks::{apply_to_source, Marks};
use crate::shaping::ARABIC_FONT;
use crate::writer::PdfVal as V;
use std::collections::{BTreeSet, HashSet};

/// Longest full name, in bytes.
const MAX_NAME: usize = 256;
/// Most parts of a name, with periods between them.
const MAX_DEPTH: usize = 16;
/// Longest choice of a list and longest description, in bytes.
const MAX_WORDS: usize = 1024;
/// Longest name a PDF can hold, in bytes.
const MAX_OPTION: usize = 127;
/// Most levels followed in the fields of a file.
const MAX_LEVELS: usize = 32;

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
    /// Delete a field with all of its boxes, on other pages too.
    Remove,
    /// A field with settings. Periods in its name put it into groups, as in `applicant.name`.
    Field(FieldDesign),
    /// Reposition the button of a radio group that stands for this option.
    MoveOption(String),
    /// Delete the button of a radio group that stands for this option. The last button takes the
    /// group with it.
    RemoveOption(String),
}

/// What kind of field to make.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldShape {
    /// Typed text.
    Text {
        /// It takes several lines.
        multiline: bool,
    },
    /// Independent check box.
    Tick,
    /// One round button. Buttons with the same field name are one group, on any page.
    Radio {
        /// What the button stands for. Unique in its group.
        option: String,
    },
    /// A list with its options in view.
    List {
        /// What can be chosen.
        options: Vec<String>,
        /// Several options can be chosen.
        multiple: bool,
    },
    /// A drop-down list.
    Combo {
        /// What can be chosen.
        options: Vec<String>,
        /// Text that is not in the list is accepted.
        editable: bool,
    },
    /// ISO calendar date, plain text in other readers.
    Date,
    /// Empty digital signature slot.
    Signature,
}

/// A field to make, and what it asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldDesign {
    /// The kind of field.
    pub shape: FieldShape,
    /// Said by screen readers and shown as a tip. The full name is used when this is empty.
    pub description: String,
    /// It has to be filled in.
    pub required: bool,
    /// It cannot be changed by the person filling in the form.
    pub read_only: bool,
    /// Most characters accepted, for text fields only.
    pub max_len: Option<usize>,
}

impl FieldDesign {
    /// A field without further settings.
    pub fn new(shape: FieldShape) -> Self {
        Self {
            shape,
            description: String::new(),
            required: false,
            read_only: false,
            max_len: None,
        }
    }

    fn flags(&self) -> i64 {
        let own = match &self.shape {
            FieldShape::Text { multiline: true } => MULTILINE,
            FieldShape::Radio { .. } => RADIO | NO_OFF,
            FieldShape::List { multiple: true, .. } => MULTIPLE,
            FieldShape::Combo { editable: true, .. } => COMBO | EDIT,
            FieldShape::Combo { .. } => COMBO,
            _ => 0,
        };
        let set = |on: bool, flag: i64| if on { flag } else { 0 };
        own | set(self.required, REQUIRED) | set(self.read_only, READ_ONLY)
    }

    fn check(&self) -> Result<()> {
        match &self.shape {
            FieldShape::Radio { option } => {
                let fits = !option.is_empty()
                    && option != "Off"
                    && option.len() <= MAX_OPTION
                    && !option.chars().any(char::is_control);
                if !fits {
                    return Err(DesignProblem::Option.into());
                }
            }
            FieldShape::List { options, .. } | FieldShape::Combo { options, .. } => {
                check_choices(options)?;
                if options.iter().any(|s| s.chars().any(char::is_control)) {
                    return Err(DesignProblem::Choices.into());
                }
            }
            _ => {}
        }
        if let Some(most) = self.max_len {
            let text = matches!(self.shape, FieldShape::Text { .. });
            if !text || !(1..=MAX_FIELD_TEXT).contains(&most) {
                return Err(DesignProblem::MaxLength.into());
            }
        }
        if self.description.len() > MAX_WORDS || self.description.chars().any(char::is_control) {
            return Err(DesignProblem::Description.into());
        }
        Ok(())
    }
}

/// Why a form was not changed. It never holds words of the form.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DesignProblem {
    /// The name is empty, too long, or has an empty part.
    Name,
    /// The name has too many parts.
    Depth,
    /// A field has this name already.
    Taken,
    /// The name is that of a group of fields, or goes on after the name of a field.
    Group,
    /// This page has no such field, or no such button.
    Missing,
    /// The field has several buttons, so the option has to be named.
    OptionNeeded,
    /// The option of a radio button is empty, too long, or `Off`.
    Option,
    /// The group has a button for this option already.
    OptionTaken,
    /// The choices are missing, repeated, too long or too many.
    Choices,
    /// The most characters are not a number that fits, or the field takes no text.
    MaxLength,
    /// The description is too long.
    Description,
    /// The box is too small or not on the page.
    Position,
    /// The document does not allow it.
    Refused,
}

impl std::fmt::Display for DesignProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Name => "a field name cannot be empty, too long or have empty parts",
            Self::Depth => "the field name has too many parts",
            Self::Taken => "a field has this name already",
            Self::Group => "a name can stand for a field or for a group, not for both",
            Self::Missing => "there is no such field on this page",
            Self::OptionNeeded => "the field has several buttons, name one of them",
            Self::Option => "the option of a radio button cannot be used",
            Self::OptionTaken => "the group has this option already",
            Self::Choices => "the choices are missing, repeated or too long",
            Self::MaxLength => "the longest text is out of range",
            Self::Description => "the description is too long",
            Self::Position => "the box does not fit on the page",
            Self::Refused => "this document does not allow new fields",
        })
    }
}

impl From<DesignProblem> for Error {
    fn from(problem: DesignProblem) -> Self {
        Self::FieldDesign(problem)
    }
}

/// What was done, in numbers. This is all that the log is told.
#[derive(Default)]
struct Done {
    /// Page and position of every box that went.
    removed: Vec<(usize, usize)>,
    kind: &'static str,
    flags: i64,
    options: usize,
    max_len: bool,
}

pub(crate) struct Design<'a> {
    removed: Cell<Option<Done>>,
    page: usize,
    name: &'a str,
    tool: FieldTool,
    rect: Rect,
    rtl: bool,
}

fn invalid() -> Error {
    Error::InvalidPdf("check the field name, choices, page and position".into())
}

fn check_name(name: &str, groups: bool) -> Result<()> {
    if name.is_empty()
        || name.len() > MAX_NAME
        || !groups && name.contains('.')
        || name.chars().any(char::is_control)
        || name.split('.').any(|part| part.trim().is_empty())
    {
        return Err(DesignProblem::Name.into());
    }
    if name.split('.').count() > MAX_DEPTH {
        return Err(DesignProblem::Depth.into());
    }
    Ok(())
}

fn check_choices(options: &[String]) -> Result<()> {
    if options.is_empty()
        || options.len() > MAX_OPTIONS
        || options
            .iter()
            .any(|s| s.trim().is_empty() || s.len() > MAX_WORDS)
        || options.iter().collect::<BTreeSet<_>>().len() != options.len()
    {
        return Err(DesignProblem::Choices.into());
    }
    Ok(())
}

impl FieldTool {
    fn action(&self) -> &'static str {
        match self {
            Self::Move => "move",
            Self::MoveOption(_) => "move_option",
            Self::Remove => "remove",
            Self::RemoveOption(_) => "remove_option",
            _ => "create",
        }
    }

    fn removes(&self) -> bool {
        matches!(self, Self::Remove | Self::RemoveOption(_))
    }

    /// The field to make. `None` for a tool that works on one that is there.
    fn settings(&self) -> Option<FieldDesign> {
        let shape = match self {
            Self::Text => FieldShape::Text { multiline: false },
            Self::Tick => FieldShape::Tick,
            Self::Choice(options) => FieldShape::Combo {
                options: options.clone(),
                editable: false,
            },
            Self::Date => FieldShape::Date,
            Self::Signature => FieldShape::Signature,
            Self::Field(design) => return Some(design.clone()),
            Self::Move | Self::Remove | Self::MoveOption(_) | Self::RemoveOption(_) => return None,
        };
        Some(FieldDesign::new(shape))
    }

    /// The same without spaces around what was typed.
    fn trimmed(mut self) -> Self {
        let trim = |s: &mut String| *s = s.trim().to_string();
        match &mut self {
            Self::Field(design) => {
                trim(&mut design.description);
                if let FieldShape::Radio { option } = &mut design.shape {
                    trim(option);
                }
            }
            Self::MoveOption(option) | Self::RemoveOption(option) => trim(option),
            _ => {}
        }
        self
    }
}

impl Done {
    /// What the log is told about a field before it is made.
    fn planned(tool: &FieldTool) -> Self {
        let Some(design) = tool.settings() else {
            return Self::default();
        };
        let (kind, options) = match &design.shape {
            FieldShape::Text { .. } => ("text", 0),
            FieldShape::Tick => ("tick", 0),
            FieldShape::Radio { .. } => ("radio", 1),
            FieldShape::List { options, .. } => ("list", options.len()),
            FieldShape::Combo { options, .. } => ("combo", options.len()),
            FieldShape::Date => ("date", 0),
            FieldShape::Signature => ("signature", 0),
        };
        Self {
            removed: Vec::new(),
            kind,
            flags: design.flags(),
            options,
            max_len: design.max_len.is_some(),
        }
    }

    /// Whether a flag that means something for this kind only is set.
    fn has(&self, kind: &str, flag: i64) -> bool {
        self.kind == kind && self.flags & flag != 0
    }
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
    ///
    /// Periods in the name of a [`FieldTool::Field`] put it into groups, which are made as they
    /// are needed and go with their last field. What is wrong is an [`Error::FieldDesign`], and
    /// then nothing has changed.
    pub fn design_field(
        &mut self,
        index: usize,
        name: &str,
        tool: FieldTool,
        rect: Rect,
        rtl: bool,
    ) -> Result<()> {
        let name = name.trim();
        let tool = tool.trimmed();
        // Numbers, kinds and settings only. Names and words of a form are private.
        let action = tool.action();
        let depth = name.split('.').take(MAX_DEPTH + 1).count();
        let planned = Done::planned(&tool);
        match self.change_form(index, name, tool, rect, rtl) {
            Ok(done) => {
                tracing::info!(
                    action,
                    kind = done.kind,
                    page = index,
                    hierarchical = depth > 1,
                    depth,
                    options_count = done.options,
                    required = done.flags & REQUIRED != 0,
                    read_only = done.flags & READ_ONLY != 0,
                    multiline = done.has("text", MULTILINE),
                    multiple = done.has("list", MULTIPLE),
                    editable = done.has("combo", EDIT),
                    has_max_len = done.max_len,
                    boxes_removed = done.removed.len(),
                    rtl,
                    "updated PDF form layout"
                );
                Ok(())
            }
            Err(error) => {
                let reason = match &error {
                    Error::FieldDesign(problem) => Some(*problem),
                    _ => None,
                };
                tracing::info!(
                    action,
                    kind = planned.kind,
                    page = index,
                    hierarchical = depth > 1,
                    depth,
                    options_count = planned.options,
                    rtl,
                    reason = reason.map(tracing::field::debug),
                    "refused PDF form layout"
                );
                Err(error)
            }
        }
    }

    fn change_form(
        &mut self,
        index: usize,
        name: &str,
        tool: FieldTool,
        rect: Rect,
        rtl: bool,
    ) -> Result<Done> {
        let making = tool.settings();
        check_name(
            name,
            making.is_none() || matches!(tool, FieldTool::Field(_)),
        )?;
        match &tool {
            FieldTool::Choice(options) => check_choices(options)?,
            FieldTool::Field(design) => design.check()?,
            _ => {}
        }
        if self.comment_notice() != EditNotice::Free {
            return Err(DesignProblem::Refused.into());
        }
        let (source, page) = self
            .mark_target(index)?
            .ok_or(Error::FieldDesign(DesignProblem::Refused))?;
        self.ensure_markable(source)?;
        let doc = self.form_source(source)?;
        if acro_form(&doc).is_some_and(|a| a.contains_key(b"XFA")) {
            return Err(DesignProblem::Refused.into());
        }
        let info = doc.page_info(page)?;
        if !tool.removes()
            && !(rect.x >= 0.
                && rect.y >= 0.
                && rect.w >= 6.
                && rect.h >= 6.
                && rect.x + rect.w <= info.width
                && rect.y + rect.h <= info.height)
        {
            return Err(DesignProblem::Position.into());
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
        let mut done = design.removed.take().unwrap_or_default();
        self.push_undo_checkpoint();
        let marks = Arc::make_mut(&mut self.current.marks);
        // The last one first, so that the positions of the others still hold.
        done.removed.sort_unstable_by(|a, b| b.cmp(a));
        for &(page, pos) in &done.removed {
            marks.widget_removed(source, page, pos);
        }
        let entries = &mut marks.entries;
        entries.values.retain(|(s, _), _| *s != source);
        entries.designs.insert(source, tail);
        Ok(done)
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

fn is_box(dict: &HDict<'_>) -> bool {
    dict.get::<HName<'_>>(b"Subtype")
        .is_some_and(|s| s.as_ref() == b"Widget")
}

/// Whether this is a reference to `id`.
fn points_to(item: &V, id: ObjId) -> bool {
    matches!(item, V::Ref(n, g) if (*n, *g) == id)
}

/// Something in the tree of fields: a group, a field, or a box of a field.
struct Node<'a> {
    id: ObjId,
    dict: HDict<'a>,
    /// Full name. A box without a name of its own has that of its field.
    name: String,
    named: bool,
    parent: Option<usize>,
}

/// The fields of a file, each one before those inside it.
struct Tree<'a> {
    nodes: Vec<Node<'a>>,
}

impl<'a> Tree<'a> {
    fn read(doc: &'a Document, fields: &[V]) -> Result<Self> {
        let xref = doc.raw_pdf().xref();
        let reader = Reader::new(doc.limits());
        let mut nodes: Vec<Node<'a>> = Vec::new();
        let mut seen = HashSet::new();
        let mut waiting = Vec::new();
        for item in fields.iter().rev() {
            let V::Ref(n, g) = item else {
                return Err(invalid());
            };
            waiting.push(((*n, *g), None, 0usize));
        }
        while let Some((id, parent, level)) = waiting.pop() {
            if !seen.insert(id) {
                continue;
            }
            let object = ObjectIdentifier::new(id.0, i32::from(id.1));
            let Some(dict) = xref.get::<HDict<'a>>(object) else {
                if parent.is_none() {
                    return Err(invalid());
                }
                continue;
            };
            let own = reader.text(&dict, b"T");
            let named = own.is_some();
            let above = parent.map(|p: usize| nodes[p].name.as_str());
            let name = match (above, own) {
                (Some(above), Some(own)) if !above.is_empty() => format!("{above}.{own}"),
                (above, None) => above.unwrap_or_default().to_string(),
                (_, Some(own)) => own,
            };
            if reader.spent() || nodes.len() + waiting.len() >= 2 * MAX_WIDGETS {
                return Err(invalid());
            }
            let kids = dict
                .get::<HArray<'_>>(b"Kids")
                .filter(|_| level < MAX_LEVELS);
            let at = nodes.len();
            if let Some(kids) = kids {
                let first = waiting.len();
                waiting.extend(kids.raw_iter().take(MAX_WIDGETS).filter_map(|kid| {
                    let MaybeRef::Ref(r) = kid else { return None };
                    Some((obj_id(r.into())?, Some(at), level + 1))
                }));
                waiting[first..].reverse();
            }
            nodes.push(Node {
                id,
                dict,
                name,
                named,
                parent,
            });
        }
        Ok(Self { nodes })
    }

    /// The field or group with this full name.
    fn find(&self, name: &str) -> Result<Option<usize>> {
        let mut found =
            (0..self.nodes.len()).filter(|i| self.nodes[*i].named && self.nodes[*i].name == name);
        let first = found.next();
        if found.next().is_some() {
            return Err(invalid());
        }
        Ok(first)
    }

    fn kids(&self, of: usize) -> Vec<usize> {
        (of + 1..self.nodes.len())
            .filter(|i| self.nodes[*i].parent == Some(of))
            .collect()
    }

    /// The boxes of a field: its own, or those inside it that have no name.
    fn boxes(&self, field: usize) -> Vec<usize> {
        if is_box(&self.nodes[field].dict) {
            return vec![field];
        }
        let mut boxes = self.kids(field);
        boxes.retain(|i| !self.nodes[*i].named && is_box(&self.nodes[*i].dict));
        boxes
    }

    /// Holds other fields, or nothing that could be filled in.
    fn is_group(&self, at: usize) -> bool {
        let node = &self.nodes[at];
        self.kids(at).iter().any(|i| self.nodes[*i].named)
            || !node.dict.contains_key(b"FT") && self.boxes(at).is_empty()
    }

    /// From the thing itself outwards.
    fn chain(&self, at: usize) -> impl Iterator<Item = &Node<'a>> + '_ {
        std::iter::successors(Some(at), move |i| self.nodes[*i].parent).map(move |i| &self.nodes[i])
    }

    fn flags(&self, at: usize) -> i64 {
        self.chain(at)
            .find_map(|n| n.dict.get::<i32>(b"Ff"))
            .map_or(0, i64::from)
    }

    fn kind(&self, at: usize) -> &'static str {
        let flags = self.flags(at);
        let ty = self
            .chain(at)
            .find_map(|n| n.dict.get::<HName<'_>>(b"FT"))
            .map(|name| name.as_ref().to_vec());
        let dated = |n: &Node<'_>| n.dict.get::<bool>(b"WathaeqISODate") == Some(true);
        match ty.as_deref() {
            Some(b"Tx") if self.chain(at).any(dated) => "date",
            Some(b"Tx") => "text",
            Some(b"Btn") if flags & PUSH != 0 => "push",
            Some(b"Btn") if flags & RADIO != 0 => "radio",
            Some(b"Btn") => "tick",
            Some(b"Ch") if flags & COMBO != 0 => "combo",
            Some(b"Ch") => "list",
            Some(b"Sig") => "signature",
            _ => "other",
        }
    }

    /// The boxes of a radio group that stand for this option.
    fn buttons(&self, limits: Limits, group: usize, option: &str) -> Vec<usize> {
        if self.kind(group) != "radio" {
            return Vec::new();
        }
        let node = &self.nodes[group];
        let listed = Reader::new(limits).exports(&lineage(&node.dict), node.id);
        let mut boxes = self.boxes(group);
        boxes.retain(|i| match &listed {
            Some(all) => all
                .iter()
                .any(|(id, text)| *id == self.nodes[*i].id && text == option),
            None => on_state(&self.nodes[*i].dict).as_deref() == Some(option.as_bytes()),
        });
        boxes
    }

    /// The options of a radio group that has them in a list, by the order of its buttons. Refused
    /// when it is not certain which button each of them belongs to, or when the list is that of a
    /// group above. Other fields can have that one too.
    fn listed(&self, doc: &Document, group: usize) -> Result<Option<Listed>> {
        if self.kind(group) != "radio" {
            return Ok(None);
        }
        let refused = || Error::FieldDesign(DesignProblem::Refused);
        let node = &self.nodes[group];
        let above = lineage(&node.dict);
        if entry(&node.dict, b"Opt").is_none() {
            let lists = |dict: &HDict<'_>| entry(dict, b"Opt").is_some();
            // What a field inherits from and what holds it should be the same, but need not be.
            if above.iter().any(lists) || self.chain(group).any(|n| lists(&n.dict)) {
                return Err(refused());
            }
            return Ok(None);
        }
        let words = Reader::new(doc.limits())
            .exports(&above, node.id)
            .ok_or_else(refused)?;
        let boxes = self.boxes(group);
        let same = |(i, (id, _)): (&usize, &(ObjId, String))| self.nodes[*i].id == *id;
        if boxes.len() != words.len() || !boxes.iter().zip(&words).all(same) {
            return Err(refused());
        }
        let states = self.states(&boxes)?;
        let numbered = (0..).zip(&states).all(|(i, s)| place_in_list(s) == Some(i));
        let named = |(state, (_, text)): (&Vec<u8>, &(ObjId, String))| state == text.as_bytes();
        if !numbered && !states.iter().zip(&words).all(named) {
            return Err(refused());
        }
        let list = array(&node.dict, b"Opt", doc.limits().max_depth)?;
        Ok(Some(Listed { list, numbered }))
    }

    /// The names of the states in which these buttons are on. Refused when one has none, or the
    /// same as another.
    fn states(&self, boxes: &[usize]) -> Result<Vec<Vec<u8>>> {
        let states: Option<Vec<_>> = boxes
            .iter()
            .map(|i| on_state(&self.nodes[*i].dict))
            .collect();
        states
            .filter(|all| all.iter().collect::<HashSet<_>>().len() == all.len())
            .ok_or(Error::FieldDesign(DesignProblem::Refused))
    }

    /// What the log is told about a field that is there.
    fn done(&self, at: usize) -> Done {
        let kind = self.kind(at);
        let options = if kind == "radio" {
            self.boxes(at).len()
        } else {
            self.chain(at)
                .find_map(|n| n.dict.get::<HArray<'_>>(b"Opt"))
                .map_or(0, |a| a.raw_iter().take(MAX_OPTIONS).count())
        };
        Done {
            removed: Vec::new(),
            kind,
            flags: self.flags(at),
            options,
            max_len: kind == "text" && self.chain(at).any(|n| n.dict.contains_key(b"MaxLen")),
        }
    }
}

/// The options of a radio group in a list.
struct Listed {
    list: Vec<V>,
    /// The states of the buttons have the numbers of their places in the list for names.
    /// Otherwise their names are the options themselves.
    numbered: bool,
}

/// Give the state in which a button is on another name, in all of its looks.
fn rename_state(looks: &mut V, was: &[u8], name: &[u8]) -> Result<()> {
    let V::Dict(states) = looks else {
        return Ok(());
    };
    if was != name && states.iter().any(|(key, _)| key == name) {
        return Err(DesignProblem::Refused.into());
    }
    for (key, _) in states.iter_mut().filter(|(key, _)| key == was) {
        *key = name.to_vec();
    }
    Ok(())
}

/// Changed objects of one revision.
struct Changes<'a> {
    depth: usize,
    updates: &'a mut BTreeMap<u32, V>,
    gens: &'a mut HashMap<u32, u16>,
}

impl Changes<'_> {
    /// The object as it will be, with the values that were just entered.
    fn load(&self, id: ObjId, dict: &HDict<'_>) -> Result<V> {
        match self.updates.get(&id.0) {
            Some(v) => Ok(v.clone()),
            None => convert_dict_preserving_refs(dict, self.depth, &[]),
        }
    }

    fn store(&mut self, id: ObjId, value: V) {
        self.gens.insert(id.0, id.1);
        self.updates.insert(id.0, value);
    }

    /// Nothing points to it any more.
    fn forget(&mut self, id: ObjId) {
        self.updates.remove(&id.0);
    }
}

/// The page of a design and the fields of its file, while they change.
struct Sheet<'a> {
    doc: &'a Document,
    tree: Tree<'a>,
    /// The number of the page, and what it points to.
    pid: ObjId,
    annots: Vec<V>,
    fields: Vec<V>,
    form: V,
}

impl Sheet<'_> {
    /// Where a box is on the page of the design.
    fn place(&self, node: usize) -> Option<usize> {
        let id = self.tree.nodes[node].id;
        self.annots.iter().position(|v| points_to(v, id))
    }

    /// The only one of these boxes, on this page.
    fn sole(&self, boxes: &[usize]) -> Result<(usize, usize)> {
        let mut here = boxes.iter().filter_map(|i| Some((*i, self.place(*i)?)));
        match (here.next(), here.next()) {
            (Some(one), None) => Ok(one),
            (None, _) => Err(DesignProblem::Missing.into()),
            _ => Err(invalid()),
        }
    }

    /// Take these boxes of `field` off their pages and out of the tree, with the groups that
    /// have nothing left. Returns where the boxes were.
    fn remove(
        &mut self,
        changes: &mut Changes<'_>,
        page: usize,
        field: usize,
        boxes: &[usize],
    ) -> Result<Vec<(usize, usize)>> {
        let gone: Vec<ObjId> = boxes.iter().map(|i| self.tree.nodes[*i].id).collect();
        let goes = |item: &V| gone.iter().any(|id| points_to(item, *id));
        let mut removed = Vec::new();
        let pages = self.doc.raw_pdf().pages();
        for (at, source) in pages.iter().enumerate() {
            // One box is on the page of the design.
            if at != page && boxes.len() == 1 {
                continue;
            }
            let raw = source.raw();
            let mut annots = if at == page {
                std::mem::take(&mut self.annots)
            } else {
                array(raw, b"Annots", changes.depth)?
            };
            let before = removed.len();
            let places = annots.iter().enumerate().filter(|(_, v)| goes(v));
            removed.extend(places.map(|(pos, _)| (at, pos)));
            annots.retain(|v| !goes(v));
            if at == page {
                self.annots = annots;
            } else if removed.len() > before {
                let id = raw.obj_id().and_then(obj_id).ok_or_else(invalid)?;
                let mut dict = convert_dict_preserving_refs(raw, changes.depth, &[b"Annots"])?;
                dict.dict_set(b"Annots", V::Array(annots));
                changes.store(id, dict);
            }
        }

        let nodes = &self.tree.nodes;
        let mut dropped = gone.clone();
        let mut last = gone.clone();
        let mut owner = if boxes == [field] {
            nodes[field].parent
        } else {
            Some(field)
        };
        loop {
            let left = |kids: &mut Vec<V>| kids.retain(|v| !last.iter().any(|i| points_to(v, *i)));
            let Some(at) = owner else {
                left(&mut self.fields);
                break;
            };
            let node = &nodes[at];
            let mut dict = changes.load(node.id, &node.dict)?;
            let mut kids = array(&node.dict, b"Kids", changes.depth)?;
            left(&mut kids);
            if !kids.is_empty() {
                dict.dict_set(b"Kids", V::Array(kids));
                changes.store(node.id, dict);
                break;
            }
            last = vec![node.id];
            dropped.push(node.id);
            owner = node.parent;
        }
        for id in &dropped {
            changes.forget(*id);
        }
        // The order of calculation names fields too.
        let acro = acro_form(self.doc);
        if let Some(acro) = acro.filter(|a| a.contains_key(b"CO")) {
            let mut order = array(&acro, b"CO", changes.depth)?;
            let all = order.len();
            order.retain(|v| !dropped.iter().any(|id| points_to(v, *id)));
            if order.len() < all {
                self.form.dict_set(b"CO", V::Array(order));
            }
        }
        tracing::debug!(
            boxes = gone.len(),
            groups = dropped.len() - gone.len(),
            "removed form fields"
        );
        Ok(removed)
    }

    /// Nothing is chosen in a radio group whose chosen button went.
    fn settle_choice(&self, changes: &mut Changes<'_>, group: usize, gone: usize) -> Result<()> {
        let nodes = &self.tree.nodes;
        let state = on_state(&nodes[gone].dict);
        let twin = |i: &usize| *i != gone && on_state(&nodes[*i].dict) == state;
        let boxes = self.tree.boxes(group);
        // The group went with its last button.
        if state.is_none() || boxes.len() < 2 || boxes.iter().any(twin) {
            return Ok(());
        }
        let refused = || Error::FieldDesign(DesignProblem::Refused);
        let node = &nodes[group];
        let mut dict = changes.load(node.id, &node.dict)?;
        let mut changed = false;
        for key in [&b"V"[..], b"DV"] {
            let Some((held, own)) = self.held(&dict, group, key)? else {
                continue;
            };
            if state.as_ref() != Some(&held) {
                continue;
            }
            // What the groups above say is about other fields too, so it stays as it is.
            if !own {
                return Err(refused());
            }
            if key == b"V" {
                dict.dict_set(key, V::name(b"Off"));
            } else {
                dict.dict_remove(key);
                // One above would take its place.
                let above = self.held(&dict, group, key)?;
                if above.is_some_and(|(state, _)| state != b"Off") {
                    return Err(refused());
                }
            }
            changed = true;
        }
        if changed {
            changes.store(node.id, dict);
        }
        Ok(())
    }

    /// The state that a radio group names under `key`, and whether it says so itself. Otherwise a
    /// group above it does. `dict` is the group as it will be. A value of null is the same as none.
    fn held(&self, dict: &V, group: usize, key: &[u8]) -> Result<Option<(Vec<u8>, bool)>> {
        // Its own dictionary comes first, unless there is nothing left in it.
        let first = match dict.dict_get(key) {
            Some(V::Name(state)) => return Ok(Some((state.clone(), true))),
            None | Some(V::Null) => 1,
            Some(_) => 0,
        };
        for (level, node) in self.tree.chain(group).enumerate().skip(first) {
            match node.dict.get::<HObject<'_>>(key) {
                None | Some(HObject::Null(_)) => {}
                Some(HObject::Name(state)) => {
                    return Ok(Some((state.as_ref().to_vec(), level == 0)));
                }
                Some(_) => return Err(DesignProblem::Refused.into()),
            }
        }
        Ok(None)
    }

    /// Name the states of these buttons of a radio group after their places. What is chosen, and
    /// what is chosen at the start, stays the same button.
    fn number(&self, changes: &mut Changes<'_>, group: usize, boxes: &[usize]) -> Result<()> {
        let refused = || Error::FieldDesign(DesignProblem::Refused);
        let nodes = &self.tree.nodes;
        let states = self.tree.states(boxes)?;
        let new = |state: &[u8]| {
            let place = states.iter().position(|s| s == state)?;
            Some(place.to_string().into_bytes())
        };
        let node = &nodes[group];
        let mut dict = changes.load(node.id, &node.dict)?;
        // This comes first: a value can be wrong when all buttons keep their names.
        for key in [&b"V"[..], b"DV"] {
            let Some((state, own)) = self.held(&dict, group, key)? else {
                continue;
            };
            if state == b"Off" {
                continue;
            }
            let name = new(&state).ok_or_else(refused)?;
            if name == state {
                continue;
            }
            // Not in the group, so it would come to mean another button.
            if !own {
                return Err(refused());
            }
            dict.dict_set(key, V::Name(name));
        }
        if states.iter().all(|s| new(s).as_ref() == Some(s)) {
            return Ok(());
        }
        changes.store(node.id, dict);
        for (place, (button, was)) in boxes.iter().zip(&states).enumerate() {
            let name = place.to_string().into_bytes();
            let node = &nodes[*button];
            let mut dict = changes.load(node.id, &node.dict)?;
            match dict.dict_get(b"AS") {
                Some(V::Name(state)) if state == was => {
                    dict.dict_set(b"AS", V::Name(name.clone()));
                }
                Some(V::Name(_)) | None => {}
                Some(_) => return Err(refused()),
            }
            // The looks can be shared with other boxes, so this one gets its own.
            let looks = node.dict.get::<HDict<'_>>(b"AP").ok_or_else(refused)?;
            let mut all = convert_dict_preserving_refs(&looks, changes.depth, &[])?;
            for key in [&b"N"[..], b"R", b"D"] {
                if let Some(HObject::Dict(states)) = looks.get::<HObject<'_>>(key) {
                    let mut states = convert_dict_preserving_refs(&states, changes.depth, &[])?;
                    rename_state(&mut states, was, &name)?;
                    all.dict_set(key, states);
                }
            }
            dict.dict_set(b"AP", all);
            changes.store(node.id, dict);
        }
        Ok(())
    }

    /// Take a button that goes out of the list of options of its group.
    fn unlist(
        &self,
        changes: &mut Changes<'_>,
        group: usize,
        gone: usize,
        listed: Listed,
    ) -> Result<()> {
        let mut boxes = self.tree.boxes(group);
        // The group goes with its last button.
        let Some(place) = boxes.iter().position(|i| *i == gone && boxes.len() > 1) else {
            return Ok(());
        };
        boxes.remove(place);
        if listed.numbered {
            self.number(changes, group, &boxes)?;
        }
        let mut list = listed.list;
        list.remove(place);
        let node = &self.tree.nodes[group];
        let mut dict = changes.load(node.id, &node.dict)?;
        dict.dict_set(b"Opt", V::Array(list));
        changes.store(node.id, dict);
        Ok(())
    }

    /// The list of options that a group needs for one more button, and the name of the state of
    /// that button. Latin options are the names of the states themselves. Other letters are not
    /// safe in a name, so they are Unicode text in a list and the states are numbers.
    fn enlist(
        &self,
        changes: &mut Changes<'_>,
        group: usize,
        option: &str,
        listed: Option<Listed>,
    ) -> Result<(Option<Vec<V>>, Vec<u8>)> {
        let boxes = self.tree.boxes(group);
        let mut list = match listed {
            Some(listed) => listed.list,
            None => {
                let mut states = boxes.iter().map(|i| on_state(&self.tree.nodes[*i].dict));
                let latin = |state: Option<Vec<u8>>| state.is_none_or(|s| s.is_ascii());
                if option.is_ascii() && states.all(latin) {
                    return Ok((None, option.as_bytes().to_vec()));
                }
                let kids = array(&self.tree.nodes[group].dict, b"Kids", changes.depth)?;
                if kids.len() != boxes.len() {
                    return Err(DesignProblem::Refused.into());
                }
                let states = self.tree.states(&boxes)?.into_iter();
                let words = states.map(|s| String::from_utf8(s).map(|s| V::text_str(&s)));
                words
                    .collect::<std::result::Result<_, _>>()
                    .map_err(|_| Error::FieldDesign(DesignProblem::Refused))?
            }
        };
        self.number(changes, group, &boxes)?;
        let state = list.len().to_string().into_bytes();
        list.push(V::text_str(option));
        Ok((Some(list), state))
    }

    /// Put the object `leaf` into the tree under its full name. Groups are used when they are
    /// there and made when they are not. Returns the last part of the name, and the group.
    fn plant<'n>(
        &mut self,
        changes: &mut Changes<'_>,
        builder: &mut PdfBuilder,
        name: &'n str,
        leaf: u32,
    ) -> Result<(&'n str, Option<V>)> {
        let (groups, last) = match name.rsplit_once('.') {
            Some((groups, last)) => (groups, last),
            None => ("", name),
        };
        // The longest part of the name that is there already.
        let mut known = groups;
        let mut parent = None;
        while !known.is_empty() {
            parent = self.tree.find(known)?;
            if parent.is_some() {
                break;
            }
            known = known.rsplit_once('.').map_or("", |(above, _)| above);
        }
        if let Some(at) = parent {
            // A new field would take on what such a group says about its fields.
            let says = [
                &b"V"[..],
                b"DV",
                b"Opt",
                b"AA",
                b"MaxLen",
                b"WathaeqISODate",
            ];
            let speaks = |n: &Node<'_>| says.iter().any(|key| entry(&n.dict, key).is_some());
            if !self.tree.is_group(at) || self.tree.chain(at).any(speaks) {
                return Err(DesignProblem::Group.into());
            }
        }
        let rest = groups[known.len()..].trim_start_matches('.');
        let fresh: Vec<&str> = if rest.is_empty() {
            Vec::new()
        } else {
            rest.split('.').collect()
        };
        let mut ids = Vec::with_capacity(fresh.len() + 1);
        for _ in &fresh {
            ids.push(builder.try_alloc_id()?);
        }
        ids.push(leaf);
        let mut above = parent.map(|at| {
            let (n, g) = self.tree.nodes[at].id;
            V::Ref(n, g)
        });
        for (part, pair) in fresh.iter().zip(ids.windows(2)) {
            let mut group = V::Dict(vec![(b"T".to_vec(), V::text_str(part))]);
            if let Some(above) = above.replace(V::obj_ref(pair[0])) {
                group.dict_set(b"Parent", above);
            }
            group.dict_set(b"Kids", V::Array(vec![V::obj_ref(pair[1])]));
            builder.set_object(pair[0], group);
        }
        match parent {
            Some(at) => {
                let node = &self.tree.nodes[at];
                let mut dict = changes.load(node.id, &node.dict)?;
                let mut kids = array(&node.dict, b"Kids", changes.depth)?;
                kids.push(V::obj_ref(ids[0]));
                dict.dict_set(b"Kids", V::Array(kids));
                changes.store(node.id, dict);
            }
            None => self.fields.push(V::obj_ref(ids[0])),
        }
        tracing::debug!(
            groups_made = fresh.len(),
            in_group = above.is_some(),
            "placed a form field in its groups"
        );
        Ok((last, above))
    }
}

impl Design<'_> {
    pub(crate) fn write(
        &self,
        doc: &Document,
        entries: (usize, &Entries),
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
        let annots = array(raw, b"Annots", depth)?;
        let mut cat = convert_dict_preserving_refs(&catalog, depth, &[b"AcroForm"])?;
        let mut form = dictionary(&catalog, b"AcroForm", depth)?;
        // Other apps are still asked to draw letters that are missing here.
        let asked = |v: &V| matches!(v.dict_get(b"NeedAppearances"), Some(V::Bool(true)));
        let shared = catalog.get_ref(b"AcroForm").map(ObjectIdentifier::from);
        let pending = match shared.and_then(obj_id) {
            Some(id) => updates.get(&id.0),
            None => updates.get(&root.0).and_then(|c| c.dict_get(b"AcroForm")),
        };
        if pending.is_some_and(asked) {
            form.dict_set(b"NeedAppearances", V::Bool(true));
        }
        let fields = acro_form(doc)
            .as_ref()
            .map(|a| array(a, b"Fields", depth))
            .transpose()?
            .unwrap_or_default();
        if fields.len() > MAX_WIDGETS || annots.len() > doc.limits().max_page_annotations {
            return Err(invalid());
        }
        let mut sheet = Sheet {
            doc,
            tree: Tree::read(doc, &fields)?,
            pid,
            annots,
            fields,
            form,
        };
        let mut changes = Changes {
            depth,
            updates,
            gens,
        };
        let (done, placed) = match self.tool.settings() {
            Some(design) => self.create(&design, &mut sheet, &mut changes, builder)?,
            None => self.rearrange(&mut sheet, &mut changes, entries, builder)?,
        };
        self.removed.set(Some(done));
        let Sheet {
            mut annots,
            fields,
            mut form,
            ..
        } = sheet;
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
            if !is_box(&d) {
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
        changes.store(root, cat);
        changes.store(pid, page);
        Ok(())
    }

    /// Move or remove a field that is there. Returns the position of the box that moved.
    fn rearrange(
        &self,
        sheet: &mut Sheet<'_>,
        changes: &mut Changes<'_>,
        entries: (usize, &Entries),
        builder: &mut PdfBuilder,
    ) -> Result<(Done, Option<usize>)> {
        let missing = || Error::FieldDesign(DesignProblem::Missing);
        let field = sheet.tree.find(self.name)?.ok_or_else(missing)?;
        if sheet.tree.is_group(field) {
            return Err(DesignProblem::Group.into());
        }
        let mut done = sheet.tree.done(field);
        let listed = match &self.tool {
            FieldTool::RemoveOption(_) => sheet.tree.listed(sheet.doc, field)?,
            _ => None,
        };
        let boxes = match &self.tool {
            FieldTool::MoveOption(option) | FieldTool::RemoveOption(option) => {
                sheet.tree.buttons(sheet.doc.limits(), field, option)
            }
            _ => sheet.tree.boxes(field),
        };
        match &self.tool {
            FieldTool::Remove => {
                if !boxes.iter().any(|i| sheet.place(*i).is_some()) {
                    return Err(missing());
                }
                done.removed = sheet.remove(changes, self.page, field, &boxes)?;
                Ok((done, None))
            }
            FieldTool::RemoveOption(_) => {
                let (button, _) = sheet.sole(&boxes)?;
                sheet.settle_choice(changes, field, button)?;
                if let Some(listed) = listed {
                    sheet.unlist(changes, field, button, listed)?;
                }
                done.removed = sheet.remove(changes, self.page, field, &[button])?;
                Ok((done, None))
            }
            _ => {
                if self.tool == FieldTool::Move && done.kind == "radio" && boxes.len() > 1 {
                    return Err(DesignProblem::OptionNeeded.into());
                }
                let (moved, pos) = sheet.sole(&boxes)?;
                let node = &sheet.tree.nodes[moved];
                let mut widget = changes.load(node.id, &node.dict)?;
                let (rect, w, h) = self.user_rect(sheet.doc)?;
                widget.dict_set(b"Rect", rect);
                let was = node.dict.get::<hayro_syntax::object::Rect>(b"Rect");
                let same = |r: hayro_syntax::object::Rect| {
                    ((r.x1 - r.x0).abs() - w).abs() < 0.01 && ((r.y1 - r.y0).abs() - h).abs() < 0.01
                };
                // Readers stretch the looks of a box to its size, and a circle is round no more.
                // What another app drew is left to them.
                let ours = node.dict.get::<HString<'_>>(b"DA");
                let ours = ours.is_some_and(|da| da.as_bytes() == DA.as_bytes());
                if ours && !was.is_some_and(same) {
                    let whole = redraw(sheet.doc, node, (w, h), entries, builder, &mut widget)?;
                    if !whole {
                        sheet.form.dict_set(b"NeedAppearances", V::Bool(true));
                    }
                }
                changes.store(node.id, widget);
                Ok((done, Some(pos)))
            }
        }
    }

    /// The box in the space of the page, and its width and height there.
    fn user_rect(&self, doc: &Document) -> Result<(V, f64, f64)> {
        let [x, y, _, _, _, _, u, v] = doc.display_quad(self.page, self.rect)?;
        let rect = V::rect(x.min(u), y.min(v), x.max(u), y.max(v));
        Ok((rect, (x - u).abs(), (y - v).abs()))
    }

    /// Make a field, or one more button of a radio group. Returns the position of its box.
    fn create(
        &self,
        design: &FieldDesign,
        sheet: &mut Sheet<'_>,
        changes: &mut Changes<'_>,
        builder: &mut PdfBuilder,
    ) -> Result<(Done, Option<usize>)> {
        let found = sheet.tree.find(self.name)?;
        if found.is_some_and(|at| sheet.tree.is_group(at)) {
            return Err(DesignProblem::Group.into());
        }
        if sheet.tree.nodes.len() >= MAX_WIDGETS
            || sheet.annots.len() >= sheet.doc.limits().max_page_annotations
        {
            return Err(invalid());
        }
        let (rect, w, h) = self.user_rect(sheet.doc)?;
        let widget = self.widget(builder, sheet.pid, rect, w, h)?;
        let button = match (&design.shape, found) {
            (FieldShape::Radio { option }, Some(group)) => {
                self.join(design, option, sheet, changes, builder, group, widget)?
            }
            (_, Some(_)) => return Err(DesignProblem::Taken.into()),
            (FieldShape::Radio { .. }, None) => {
                self.start_group(design, sheet, changes, builder, widget)?
            }
            (_, None) => {
                let id = builder.try_alloc_id()?;
                let mut widget = widget;
                let (last, above) = sheet.plant(changes, builder, self.name, id)?;
                widget.dict_set(b"T", V::text_str(last));
                if let Some(above) = above {
                    widget.dict_set(b"Parent", above);
                    // Nothing is taken over from a group.
                    widget.dict_set(b"Ff", V::Int(design.flags()));
                }
                builder.set_object(id, widget);
                id
            }
        };
        let placed = sheet.annots.len();
        sheet.annots.push(V::obj_ref(button));
        self.prepare_form(design, sheet, builder)?;
        Ok((Done::planned(&self.tool), Some(placed)))
    }

    /// A new radio group with its first button.
    fn start_group(
        &self,
        design: &FieldDesign,
        sheet: &mut Sheet<'_>,
        changes: &mut Changes<'_>,
        builder: &mut PdfBuilder,
        mut button: V,
    ) -> Result<u32> {
        let id = builder.try_alloc_id()?;
        let (last, above) = sheet.plant(changes, builder, self.name, id)?;
        button.dict_set(b"Parent", V::obj_ref(id));
        let list = match &design.shape {
            FieldShape::Radio { option } if !option.is_ascii() => {
                name_button(&mut button, b"0");
                Some(V::Array(vec![V::text_str(option)]))
            }
            _ => None,
        };
        let first = builder.try_add_object(button)?;
        let mut group = V::Dict(vec![
            (b"FT".to_vec(), V::name(b"Btn")),
            (b"Ff".to_vec(), V::Int(design.flags())),
            (b"T".to_vec(), V::text_str(last)),
            (b"TU".to_vec(), V::text_str(self.described(design))),
            (b"V".to_vec(), V::name(b"Off")),
            (b"Kids".to_vec(), V::Array(vec![V::obj_ref(first)])),
        ]);
        if let Some(list) = list {
            group.dict_set(b"Opt", list);
        }
        if let Some(above) = above {
            group.dict_set(b"Parent", above);
        }
        builder.set_object(id, group);
        Ok(first)
    }

    /// One more button for a radio group. What the group asks for follows the newest button.
    #[allow(clippy::too_many_arguments)]
    fn join(
        &self,
        design: &FieldDesign,
        option: &str,
        sheet: &Sheet<'_>,
        changes: &mut Changes<'_>,
        builder: &mut PdfBuilder,
        group: usize,
        mut button: V,
    ) -> Result<u32> {
        let tree = &sheet.tree;
        let node = &tree.nodes[group];
        // A lone button that is its own group cannot take another one.
        if tree.kind(group) != "radio" || is_box(&node.dict) {
            return Err(DesignProblem::Taken.into());
        }
        let listed = tree.listed(sheet.doc, group)?;
        if !tree.buttons(sheet.doc.limits(), group, option).is_empty() {
            return Err(DesignProblem::OptionTaken.into());
        }
        // A longer list could not be read again.
        if tree.boxes(group).len() >= MAX_OPTIONS {
            return Err(DesignProblem::Refused.into());
        }
        let (list, state) = sheet.enlist(changes, group, option, listed)?;
        name_button(&mut button, &state);
        button.dict_set(b"Parent", V::Ref(node.id.0, node.id.1));
        let id = builder.try_add_object(button)?;
        let mut dict = changes.load(node.id, &node.dict)?;
        let mut kids = array(&node.dict, b"Kids", changes.depth)?;
        kids.push(V::obj_ref(id));
        dict.dict_set(b"Kids", V::Array(kids));
        if let Some(list) = list {
            dict.dict_set(b"Opt", V::Array(list));
        }
        let kept = tree.flags(group) & !(REQUIRED | READ_ONLY);
        let asked = design.flags() & (REQUIRED | READ_ONLY);
        dict.dict_set(b"Ff", V::Int(kept | asked));
        if !design.description.is_empty() {
            dict.dict_set(b"TU", V::text_str(&design.description));
        }
        changes.store(node.id, dict);
        Ok(id)
    }

    /// Settings of the whole form that a new field needs.
    fn prepare_form(
        &self,
        design: &FieldDesign,
        sheet: &mut Sheet<'_>,
        builder: &mut PdfBuilder,
    ) -> Result<()> {
        let depth = sheet.doc.limits().max_depth;
        let acro = acro_form(sheet.doc);
        let form = &mut sheet.form;
        if design.shape == FieldShape::Signature {
            let flags = form.dict_get(b"SigFlags").and_then(V::as_i64).unwrap_or(0);
            form.dict_set(b"SigFlags", V::Int(flags | 1));
        }
        if let FieldShape::List { options, .. } = &design.shape {
            let drawn = missing_letter(ARABIC_FONT, &options.concat());
            if !matches!(drawn, Ok(None)) {
                form.dict_set(b"NeedAppearances", V::Bool(true));
            }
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
        Ok(())
    }

    fn described<'d>(&'d self, design: &'d FieldDesign) -> &'d str {
        if design.description.is_empty() {
            self.name
        } else {
            &design.description
        }
    }

    /// The box of a field with all that the field asks for. That of a radio button leaves this to
    /// its group.
    fn widget(&self, builder: &mut PdfBuilder, pid: ObjId, rect: V, w: f64, h: f64) -> Result<V> {
        let design = self.tool.settings().ok_or_else(invalid)?;
        let mut d = V::Dict(vec![]);
        d.dict_set(b"Type", V::name(b"Annot"));
        d.dict_set(b"Subtype", V::name(b"Widget"));
        d.dict_set(b"F", V::Int(4));
        d.dict_set(b"P", V::Ref(pid.0, pid.1));
        d.dict_set(b"Rect", rect);
        d.dict_set(b"DA", V::text_str(DA));
        let mut look = vec![
            (b"BC".to_vec(), V::Array(vec![V::Real(0.3)])),
            (b"BG".to_vec(), V::Array(vec![V::Int(1)])),
        ];
        let radio = matches!(design.shape, FieldShape::Radio { .. });
        if radio {
            look.push((b"CA".to_vec(), V::text_str("l")));
        } else {
            let ft: &[u8] = match &design.shape {
                FieldShape::Tick | FieldShape::Radio { .. } => b"Btn",
                FieldShape::Signature => b"Sig",
                FieldShape::List { options, .. } | FieldShape::Combo { options, .. } => {
                    let shown = options.iter().map(|s| V::text_str(s)).collect();
                    d.dict_set(b"Opt", V::Array(shown));
                    b"Ch"
                }
                FieldShape::Date => {
                    d.dict_set(b"WathaeqISODate", V::Bool(true));
                    d.dict_set(b"MaxLen", V::Int(10));
                    b"Tx"
                }
                FieldShape::Text { .. } => b"Tx",
            };
            d.dict_set(b"FT", V::name(ft));
            d.dict_set(b"T", V::text_str(self.name));
            d.dict_set(b"TU", V::text_str(self.described(&design)));
            d.dict_set(b"Q", V::Int(if self.rtl { 2 } else { 0 }));
            if design.flags() != 0 {
                d.dict_set(b"Ff", V::Int(design.flags()));
            }
            if let Some(most) = design.max_len {
                d.dict_set(b"MaxLen", V::Int(most as i64));
            }
        }
        d.dict_set(b"MK", V::Dict(look));
        let edge = if radio {
            circle(w / 2., h / 2., w.min(h) / 2. - 0.5)
        } else {
            format!("0.5 0.5 {:.3} {:.3} re", w - 1., h - 1.)
        };
        let frame = Frame {
            w,
            h,
            border: 1.,
            matrix: None,
            mark: None,
            ops: format!("q 1 g 0.3 G {edge} B Q\n"),
        };
        let kind = if radio {
            FieldKind::Radio
        } else {
            FieldKind::CheckBox
        };
        let appearance = |on| button_appearance(&frame, kind, &read_style(DA.as_bytes()), on);
        let states = |builder: &mut PdfBuilder, on: &[u8]| -> Result<V> {
            Ok(V::Dict(vec![
                (
                    b"Off".to_vec(),
                    V::obj_ref(builder.try_add_object(appearance(false))?),
                ),
                (
                    on.to_vec(),
                    V::obj_ref(builder.try_add_object(appearance(true))?),
                ),
            ]))
        };
        let normal = match &design.shape {
            FieldShape::Tick => {
                d.dict_set(b"V", V::name(b"Off"));
                d.dict_set(b"AS", V::name(b"Off"));
                states(builder, b"Yes")?
            }
            FieldShape::Radio { option } => {
                d.dict_set(b"AS", V::name(b"Off"));
                states(builder, option.as_bytes())?
            }
            FieldShape::List { options, .. } => {
                d.dict_set(b"TI", V::Int(0));
                let drawn = self.list(&design, options, &frame, builder)?;
                V::obj_ref(builder.try_add_object(drawn)?)
            }
            _ => V::obj_ref(builder.try_add_object(appearance(false))?),
        };
        d.dict_set(b"AP", V::Dict(vec![(b"N".to_vec(), normal)]));
        Ok(d)
    }

    /// A list with its first options, so that it can be printed before it is filled in.
    fn list(
        &self,
        design: &FieldDesign,
        options: &[String],
        frame: &Frame,
        builder: &mut PdfBuilder,
    ) -> Result<V> {
        let style = read_style(DA.as_bytes());
        let field = RawField {
            name: String::new(),
            calculated: false,
            formula: None,
            label: String::new(),
            described: false,
            kind: FieldKind::List,
            flags: design.flags(),
            ids: Vec::new(),
            widgets: Vec::new(),
            options: options
                .iter()
                .map(|s| (V::text_str(s), s.clone()))
                .collect(),
            max_len: None,
            value: FieldValue::Items(Vec::new()),
            default: FieldValue::Items(Vec::new()),
            da: DA.as_bytes().to_vec(),
            align: Some(if self.rtl { 2 } else { 0 }),
            format: FieldFormat::Plain,
            scripted: false,
            read_only: design.read_only,
            top: 0,
        };
        let mut fonts = Fonts {
            resources: None,
            bytes: ARABIC_FONT,
            embedded: None,
            plain: None,
            gaps: false,
        };
        match list_appearance(frame, &field, &style, &[], &mut fonts, builder) {
            Ok((drawn, _)) => {
                if let Some(font) = fonts.embedded.take() {
                    font.finish(builder)?;
                }
                Ok(drawn)
            }
            // Other apps draw it, as the form asks them to.
            Err(Error::NoTextWriting) => {
                Ok(button_appearance(frame, FieldKind::CheckBox, &style, false))
            }
            Err(error) => Err(error),
        }
    }
}
const DA: &str = "/WathHelv 0 Tf 0 g";

/// Name the state in which a new button is on.
fn name_button(button: &mut V, name: &[u8]) {
    let looks = button.dict_get(b"AP").and_then(|ap| ap.dict_get(b"N"));
    let Some(V::Dict(mut states)) = looks.cloned() else {
        return;
    };
    for (key, _) in states.iter_mut().filter(|(key, _)| key != b"Off") {
        *key = name.to_vec();
    }
    button.dict_set(b"AP", V::Dict(vec![(b"N".to_vec(), V::Dict(states))]));
}

/// Draw one of our own boxes for another size, with the value it has now. False when letters are
/// missing here, which other apps are asked to draw then.
fn redraw(
    doc: &Document,
    node: &Node<'_>,
    (w, h): (f64, f64),
    (source, entries): (usize, &Entries),
    builder: &mut PdfBuilder,
    widget: &mut V,
) -> Result<bool> {
    let form = read_form(doc);
    let field = form
        .iter()
        .enumerate()
        .find(|(_, f)| f.widgets.iter().any(|w| w.id == node.id));
    let radio = field.is_some_and(|(_, f)| f.kind == FieldKind::Radio);
    let look = frame(&node.dict, [0., 0., w, h], radio)?;
    let bare = |style: &Style| button_appearance(&look, FieldKind::CheckBox, style, false);
    // A place for a signature has nothing in it yet.
    let Some((index, field)) = field else {
        let drawn = builder.try_add_object(bare(&read_style(DA.as_bytes())))?;
        widget.dict_set(b"AP", V::Dict(vec![(b"N".to_vec(), V::obj_ref(drawn))]));
        return Ok(true);
    };
    let style = read_style(&field.da);
    let value = entries.values.get(&(source, index)).unwrap_or(&field.value);
    let bytes = entries.font.as_deref().unwrap_or(ARABIC_FONT);
    let mut fonts = Fonts::new(doc, bytes);
    let drawn = match value {
        FieldValue::On(_) => {
            let state = on_state(&node.dict).unwrap_or_else(|| b"Yes".to_vec());
            let mut states = Vec::new();
            for (name, on) in [(b"Off".to_vec(), false), (state, true)] {
                let drawn = button_appearance(&look, field.kind, &style, on);
                states.push((name, V::obj_ref(builder.try_add_object(drawn)?)));
            }
            widget.dict_set(b"AP", V::Dict(vec![(b"N".to_vec(), V::Dict(states))]));
            return Ok(true);
        }
        FieldValue::Text(text) => {
            let shown = settled(&field.format, text).map_or_else(|_| text.clone(), |pair| pair.1);
            if shown.trim().is_empty() {
                Ok((bare(&style), None))
            } else {
                text_appearance(&look, field, &style, &shown, &mut fonts, builder)
                    .map(|drawn| (drawn, None))
            }
        }
        FieldValue::Items(items) => {
            list_appearance(&look, field, &style, items, &mut fonts, builder)
                .map(|(drawn, top)| (drawn, Some(top)))
        }
    };
    let (drawn, top, whole) = match drawn {
        Ok((drawn, top)) => (drawn, top, !fonts.gaps),
        Err(Error::NoTextWriting) => (bare(&style), None, false),
        Err(error) => return Err(error),
    };
    if let Some(font) = fonts.embedded.take() {
        font.finish(builder)?;
    }
    if let Some(top) = top {
        widget.dict_set(b"TI", V::Int(top as i64));
    }
    let drawn = builder.try_add_object(drawn)?;
    widget.dict_set(b"AP", V::Dict(vec![(b"N".to_vec(), V::obj_ref(drawn))]));
    Ok(whole)
}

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
