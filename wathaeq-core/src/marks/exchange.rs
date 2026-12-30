// SPDX-License-Identifier: MPL-2.0
//! Interchange of comments in PDF user space: notes, text markup, drawings, stamps, replies and
//! what was decided about them.
//!
//! Every format goes through the same `Item`. What none of them can carry is counted, so that
//! nobody is told that everything was saved when it was not.
use super::*;
mod web;
use crate::publication::traced;
use drawing::{append, corners, directed, pairs, MAX_POINTS};
use hayro_syntax::reader::{Reader, ReaderContext, ReaderExt};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt::Write;
pub use web::{export_web, export_web_session};

/// Maximum size of an interchange file, on disk.
pub const MAX_BYTES: usize = 16 * 1024 * 1024;
/// Every comment can come with a decision.
const MAX_ITEMS: usize = 2 * MAX_LISTED_MARKS;
/// Most XML nodes in a file, read or written.
const MAX_XFDF_NODES: usize = 100_000;
/// Room for a name, an author, a date or a decision.
const MAX_FDF_META_BYTES: usize = 16 * 1024;
/// Longest text of a stamp that is transferred, in characters.
const MAX_STAMP: usize = 1_000;
/// Longest name of an annotation that is kept, in characters.
const MAX_NAME: usize = 256;
/// Between a name that was taken already and the number that tells the second one apart. No other
/// app writes this, so `note` and `note.1` stay two names.
const COLLISION: &str = "-wathaeq-dup-";
/// Longest chain of answers followed.
const DEEPEST: usize = 256;
/// Files round coordinates.
const NEAR: f64 = 0.02;
const YELLOW: [u8; 3] = [255, 226, 102];
const TYPES: [(&str, MarkKind); 6] = [
    ("text", MarkKind::Note),
    ("highlight", MarkKind::Highlight),
    ("underline", MarkKind::Underline),
    ("strikeout", MarkKind::StrikeOut),
    ("squiggly", MarkKind::Squiggly),
    ("caret", MarkKind::Caret),
];
fn bad() -> Error {
    Error::InvalidPdf("invalid or unsupported comment file".into())
}

/// A comment file, and how many of the comments are in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Export {
    /// The file. It holds no comments when `exported` is zero.
    pub bytes: Vec<u8>,
    /// Comments and replies in the file.
    pub exported: usize,
    /// Comments and replies left out: of a kind that is not transferred, or answers to one.
    pub skipped: usize,
}

/// One annotation on its way into a file or out of it.
#[derive(Debug, Clone)]
struct Item {
    /// Stays the same in every file and in the document. Empty when a file gives none.
    name: String,
    /// The name was given to it, and not made up out of what it says.
    named: bool,
    page: usize,
    /// The name of the comment that this is a reply to, or a decision about.
    answers: Option<String>,
    /// It is no comment, but says what was decided about one.
    decision: bool,
    /// `None` for what is not known here, and for the check mark one person gives a comment for
    /// themselves.
    state: Option<ReviewState>,
    /// The quads are empty for drawings and for replies out of a file.
    mark: NewMark,
    /// Its points are page coordinates here.
    drawing: Option<StoredDrawing>,
}

pub(crate) fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\n', "&#10;")
        .replace('\t', "&#9;")
}
pub(crate) fn hex(s: &str) -> String {
    let mut out = String::from("<FEFF");
    for c in s.encode_utf16() {
        write!(out, "{c:04X}").unwrap();
    }
    out.push('>');
    out
}
fn numbers(v: impl Iterator<Item = f64>, sep: &str) -> String {
    v.map(|n| format!("{n:.6}")).collect::<Vec<_>>().join(sep)
}
/// Text without the characters that XML has no way to write.
fn plain(s: &str) -> String {
    s.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|c| matches!(c, '\n' | '\t') || !c.is_control())
        .filter(|c| !matches!(c, '\u{fffe}' | '\u{ffff}'))
        .collect()
}
/// A name without what tells the tools of this app.
fn base(mut name: &str) -> &str {
    while let Some(rest) = [drawing::NAME, typed::NAME]
        .iter()
        .find_map(|own| name.strip_prefix(own))
    {
        name = rest;
    }
    name
}
/// Text markup has its place in the lines of the page.
fn marks_text(kind: MarkKind) -> bool {
    matches!(
        kind,
        MarkKind::Highlight | MarkKind::Underline | MarkKind::StrikeOut | MarkKind::Squiggly
    )
}

impl Item {
    fn frame(&self) -> [f64; 4] {
        match &self.drawing {
            Some(drawing) => drawing.frame(self.mark.kind),
            None => quads_bounds(&self.mark.quads),
        }
    }

    /// It says no more than an import takes.
    fn short(&self) -> bool {
        self.mark.text.chars().count() <= MAX_MARK_TEXT
    }

    /// It can be drawn, so a file with it can be read again.
    fn sound(&self) -> bool {
        let shaped = match &self.drawing {
            Some(drawing) => drawing.validate(self.mark.kind).is_ok(),
            None => (1..=4096).contains(&self.mark.quads.len()),
        };
        let stamp = self.mark.kind != MarkKind::Stamp
            || !self.mark.text.trim().is_empty() && self.mark.text.chars().count() <= MAX_STAMP;
        let [a, b, c, d] = self.frame();
        let quads = self.mark.quads.iter().flatten();
        shaped
            && stamp
            && self.short()
            && a < c
            && b < d
            && quads
                .copied()
                .chain([a, b, c, d])
                .all(|v| v.is_finite() && v.abs() <= 1e7)
    }

    /// What has to be equal, and the numbers that have to be near, for two to be the same.
    fn identity(&self) -> (Key, Vec<f64>) {
        let (kind, quads) = (self.mark.kind, &self.mark.quads);
        let (mut starts, mut closed) = (Vec::new(), false);
        let coords = match &self.drawing {
            Some(drawing) => {
                (starts, closed) = (drawing.starts.clone(), drawing.closed);
                if matches!(kind, MarkKind::Rectangle | MarkKind::Oval) {
                    bounds(drawing.points.iter().map(|p| (p[0], p[1]))).to_vec()
                } else {
                    drawing.points.iter().flatten().copied().collect()
                }
            }
            // A stamp is as high as its words need, so only its first corner counts.
            None if kind == MarkKind::Stamp => quads.iter().flat_map(|q| [q[0], q[1]]).collect(),
            None if marks_text(kind) => quads.iter().flatten().copied().collect(),
            // The others lose their direction on save.
            None => quads_bounds(quads).to_vec(),
        };
        let key = Key {
            page: self.page,
            kind,
            color: self.mark.color,
            fill: self.drawing.as_ref().and_then(|d| d.fill),
            closed,
            starts,
            count: coords.len(),
            author: plain(&self.mark.author),
            text: plain(&self.mark.text),
        };
        (key, coords)
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Key {
    page: usize,
    kind: MarkKind,
    color: [u8; 3],
    fill: Option<[u8; 3]>,
    closed: bool,
    starts: Vec<usize>,
    count: usize,
    author: String,
    text: String,
}

/// As much of a name as is kept with `more` characters after it.
fn head(name: &str, more: usize) -> &str {
    let end = name.char_indices().nth(MAX_NAME.saturating_sub(more));
    end.map_or(name, |(end, _)| &name[..end])
}

/// Gives every annotation a name of its own.
#[derive(Default)]
struct Names(HashMap<String, usize>);
impl Names {
    fn take(&mut self, name: &str) -> String {
        let mut own = name.to_owned();
        while self.0.contains_key(&own) {
            let count = self.0.entry(name.to_owned()).or_default();
            *count += 1;
            own = format!("{COLLISION}{count}");
            own.insert_str(0, head(name, own.len()));
        }
        self.0.insert(own.clone(), 1);
        own
    }
}

/// The name that an annotation was given.
#[derive(Debug, Clone)]
struct Own {
    name: String,
    /// The same in every way that files write it.
    iri: String,
}
impl Own {
    fn of(item: &Item) -> Option<Self> {
        let name = plain(base(&item.name));
        let fits = item.named && !name.trim().is_empty() && name.chars().count() <= MAX_NAME;
        fits.then(|| Self {
            iri: web::iri(&name),
            name,
        })
    }

    /// Whether this name in the document is what [`Names::take`] made of one in a file.
    fn renamed_from(&self, incoming: &Self) -> bool {
        self.name
            .rsplit_once(COLLISION)
            .is_some_and(|(kept, number)| {
                !number.is_empty()
                    && number.bytes().all(|b| b.is_ascii_digit())
                    && (kept == head(&incoming.name, COLLISION.len() + number.len())
                        || web::iri(kept) == incoming.iri)
            })
    }
}

/// What looks the same in the document, by where it is, with its name.
type Known<T> = Vec<(T, Option<Own>, MarkId)>;

/// The one of `known` that a comment of a file is, if any. The one with its name comes first, then
/// one without a name or with one that was made of its name. One with another name is never it.
/// `claimed` has the names in the file of those found before, so that two comments of a file do
/// not become one.
fn find_same<T>(
    known: &[(T, Option<Own>, MarkId)],
    own: Option<&Own>,
    claimed: &mut HashMap<MarkId, String>,
    near: impl Fn(&T) -> bool,
) -> Option<MarkId> {
    let Some(own) = own else {
        return known.iter().find(|(at, ..)| near(at)).map(|k| k.2);
    };
    let free = |id: &MarkId| claimed.get(id).is_none_or(|iri| *iri == own.iri);
    let exact = known.iter().find(|(at, name, id)| {
        name.as_ref().is_some_and(|name| name.iri == own.iri) && free(id) && near(at)
    });
    let found = exact.or_else(|| {
        known.iter().find(|(at, name, id)| {
            name.as_ref().is_none_or(|name| name.renamed_from(own)) && free(id) && near(at)
        })
    });
    let id = found?.2;
    claimed.entry(id).or_insert_with(|| own.iri.clone());
    Some(id)
}

/// What the list of comments does not say about one of them.
#[derive(Default)]
struct Facts {
    name: String,
    drawing: Option<(MarkKind, StoredDrawing)>,
    /// The words and the place of a stamp.
    stamp: Option<(String, Quad)>,
}

impl Facts {
    fn new(added: &Added) -> Self {
        let mark = &added.mark;
        let place = |d: &StoredDrawing| StoredDrawing {
            points: d.placed(mark.kind, quads_bounds(&mark.quads)),
            ..d.clone()
        };
        Self {
            name: added.plain_name(),
            drawing: added
                .drawing
                .as_ref()
                .and_then(|d| Some((mark.kind, place(d).usable(mark.kind)?))),
            stamp: None,
        }
    }

    fn read(dict: &HDict<'_>, mark: &Mark, moved: Option<Quad>, limits: Limits) -> Self {
        let mut drawing = drawing::read(dict);
        let rect = dict.get::<hayro_syntax::object::Rect>(b"Rect");
        if let (Some(to), Some(r)) = (moved, rect) {
            let from = [
                r.x0.min(r.x1),
                r.y0.min(r.y1),
                r.x0.max(r.x1),
                r.y0.max(r.y1),
            ];
            let to = quads_bounds(&[to]);
            drawing = drawing.map(|(kind, path)| (kind, path.moved(kind, from, to)));
        }
        let is_stamp = |d: &HDict<'_>| {
            d.get::<HName<'_>>(b"Subtype")
                .is_some_and(|n| n.as_ref() == b"Stamp")
        };
        let stamp = (mark.kind == MarkKind::Other && is_stamp(dict))
            .then(|| foreign_stamp(dict, &mark.text, &mark.quads))
            .flatten();
        Self {
            name: base(&read_text(dict, b"NM", limits)).to_owned(),
            drawing,
            stamp,
        }
    }
}

/// A stamp of another app that its name describes. Any other one is only its own picture.
fn foreign_stamp(dict: &HDict<'_>, text: &str, quads: &[Quad]) -> Option<(String, Quad)> {
    let name = dict.get::<HName<'_>>(b"Name")?;
    typed::stamp_words(name.as_str(), "")?;
    let words = typed::stamp_words(name.as_str(), text)?;
    let degrees = dict.get::<i32>(b"Rotate").unwrap_or(0);
    Some((words, typed::turned(quads_bounds(quads), degrees)))
}

/// The listed comments as they can be written, in the same order. `None` for what cannot be.
fn describe(edit: &EditSession, rows: &[Mark]) -> Result<Vec<Option<Item>>> {
    let marks = &edit.current.marks;
    let added: HashMap<u64, &Added> = marks.added.iter().map(|a| (a.id, a)).collect();
    let mut facts: Vec<Option<Facts>> = rows.iter().map(|_| None).collect();
    // Each page is read once.
    let mut wanted: BTreeMap<(usize, usize), HashMap<usize, Vec<usize>>> = BTreeMap::new();
    for (row, m) in rows.iter().enumerate() {
        match m.id.mark {
            MarkRef::New(id) => facts[row] = added.get(&id).map(|a| Facts::new(a)),
            MarkRef::Existing(index) => wanted
                .entry((m.id.source, m.id.page))
                .or_default()
                .entry(index)
                .or_default()
                .push(row),
        }
    }
    for ((source, page), wanted) in wanted {
        let doc = edit.form_source(source)?;
        let xref = doc.raw_pdf().xref();
        let annots = doc
            .raw_pdf()
            .pages()
            .get(page)
            .and_then(|p| p.raw().get::<HArray<'_>>(b"Annots"));
        for (index, item) in annots.iter().flat_map(HArray::raw_iter).enumerate() {
            let Some(targets) = wanted.get(&index) else {
                continue;
            };
            let dict = match item {
                MaybeRef::Ref(r) => xref.get::<HDict<'_>>(r.into()),
                MaybeRef::NotRef(HObject::Dict(d)) => Some(d),
                MaybeRef::NotRef(_) => None,
            };
            let Some(dict) = dict else { continue };
            let moved = marks
                .changed
                .get(&(source, page, index))
                .and_then(|c| c.quad);
            for &row in targets {
                facts[row] = Some(Facts::read(&dict, &rows[row], moved, doc.limits()));
            }
        }
    }
    let items = rows.iter().zip(facts).map(|(m, facts)| item(m, facts?));
    Ok(items.collect())
}

fn item(m: &Mark, facts: Facts) -> Option<Item> {
    let markup = TYPES.iter().any(|(_, k)| *k == m.kind);
    let mut mark = NewMark {
        kind: m.kind,
        quads: m.quads.clone(),
        color: m.color.unwrap_or(if markup { YELLOW } else { [0; 3] }),
        text: plain(&m.text),
        author: plain(&m.author),
        date: plain(&m.date),
    };
    let mut drawing = None;
    if m.answers.is_some() {
        if m.kind != MarkKind::Note {
            return None;
        }
    } else if let (false, Some((kind, path))) = (markup, facts.drawing) {
        mark.kind = kind;
        mark.quads = Vec::new();
        drawing = Some(path);
    } else if let Some((words, quad)) = facts.stamp {
        (mark.kind, mark.text, mark.quads) = (MarkKind::Stamp, words, vec![quad]);
    } else if !markup && !(m.kind == MarkKind::Stamp && !m.text.trim().is_empty()) {
        return None;
    }
    let mut item = Item {
        name: plain(&facts.name),
        named: true,
        page: m.page,
        answers: None,
        decision: false,
        state: None,
        mark,
        drawing,
    };
    if item.name.is_empty() || item.name.chars().count() > MAX_NAME {
        // The same comment gets the same name each time.
        let (key, coords) = item.identity();
        let seen = format!("{key:?}{}{}", numbers(coords.into_iter(), " "), m.date);
        let digest = format!("{:x}", Sha256::digest(seen));
        item.name = format!("wathaeq-{}", &digest[..24]);
        item.named = false;
    }
    Some(item)
}

/// What is written of the listed comments, each before its replies and decisions, and how many of
/// them that are. `fits` says whether the format can show the place of a comment.
fn collect(
    edit: &EditSession,
    rows: &[Mark],
    fits: impl Fn(&Item) -> bool,
) -> Result<(Vec<Item>, usize)> {
    // A list that was cut short must not pass for all of it.
    if rows.is_empty() || edit.marks_capped() {
        return Err(bad());
    }
    let mut items = describe(edit, rows)?;
    let mut names = Names::default();
    let mut heads: HashMap<(usize, MarkId), String> = HashMap::new();
    for (m, slot) in rows.iter().zip(&mut items) {
        if m.answers.is_some() {
            continue;
        }
        *slot = slot.take().filter(|item| item.sound() && fits(item));
        if let Some(item) = slot {
            item.name = names.take(&item.name);
            heads.insert((m.page, m.id), item.name.clone());
        }
    }
    let (mut out, mut exported) = (Vec::new(), 0);
    for (m, item) in rows.iter().zip(items) {
        let Some(mut item) = item else { continue };
        if let Some(to) = m.answers {
            // Without its comment, a reply would say something about nothing.
            let head = heads.get(&(m.page, to)).filter(|_| item.short());
            let Some(head) = head else { continue };
            item.answers = Some(head.clone());
            item.name = names.take(&item.name);
        }
        exported += 1;
        let decision = (m.state != ReviewState::None).then(|| {
            let author = plain(&m.state_by);
            let text = m.state.sentence(&author);
            Item {
                name: names.take(&format!("{}-state", item.name)),
                named: true,
                page: m.page,
                answers: Some(item.name.clone()),
                decision: true,
                state: Some(m.state),
                mark: threads::beside(quads_bounds(&m.quads), text, &author, ""),
                drawing: None,
            }
        });
        out.push(item);
        out.extend(decision);
    }
    Ok((out, exported))
}

/// Run an export and record how much of it there is, never what it says.
fn counted(format: &'static str, run: impl FnOnce() -> Result<Export>) -> Result<Export> {
    traced(format, "export", || {
        let done = run()?;
        tracing::info!(
            format,
            exported_count = done.exported,
            skipped_count = done.skipped,
            "annotation export counted"
        );
        Ok(done)
    })
}

/// The listed notes and text markup without their names, as a list alone tells them, except for
/// those that say more than an import takes. Fails when there are none.
fn basics(rows: &[Mark]) -> Result<Vec<Item>> {
    let listed = |m: &&Mark| {
        let markup = m.kind == MarkKind::Note || marks_text(m.kind);
        markup && m.answers.is_none()
    };
    let items: Option<Vec<Item>> = rows
        .iter()
        .filter(listed)
        .map(|m| {
            let mut item = item(m, Facts::default())?;
            item.name.clear();
            (1..=4096).contains(&item.mark.quads.len()).then_some(item)
        })
        .collect();
    let mut items = items.ok_or_else(bad)?;
    items.retain(Item::short);
    if items.is_empty() {
        return Err(bad());
    }
    Ok(items)
}

/// Export the listed notes and text markup in display order, as FDF or as XFDF. Fails when there
/// are none. Everything else is left out without a word: use [`export_session`] for replies,
/// decisions, drawings and stamps, and to learn how many comments are not in the file.
pub fn export(rows: &[Mark], fdf: bool) -> Result<Vec<u8>> {
    traced(if fdf { "fdf" } else { "xfdf" }, "export", || {
        document(&basics(rows)?, fdf)
    })
}

/// Export the listed comments of `edit` in display order, as FDF or as XFDF, with replies,
/// decisions, drawings and stamps. Fails for an empty list. Comments that cannot be transferred
/// are counted in [`Export::skipped`].
pub fn export_session(edit: &EditSession, rows: &[Mark], fdf: bool) -> Result<Export> {
    counted(if fdf { "fdf" } else { "xfdf" }, || {
        let (items, exported) = collect(edit, rows, |_| true)?;
        Ok(Export {
            bytes: document(&items, fdf)?,
            exported,
            skipped: rows.len() - exported,
        })
    })
}

/// How many XML nodes [`write_xfdf`] makes of an item.
fn nodes(item: &Item) -> usize {
    let path = match (&item.drawing, item.mark.kind) {
        (Some(drawing), MarkKind::Ink) => 1 + 2 * (drawing.starts.len() + 1),
        (Some(_), MarkKind::Other) => 2,
        _ => 0,
    };
    2 + usize::from(!item.mark.text.is_empty()) + path
}

fn document(items: &[Item], fdf: bool) -> Result<Vec<u8>> {
    let write: fn(&mut String, &Item) = if fdf { write_fdf } else { write_xfdf };
    let (head, tail) = if fdf {
        (
            "%FDF-1.2\n1 0 obj\n<< /FDF << /Annots [\n",
            "] >> >>\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF\n",
        )
    } else {
        (
            r#"<?xml version="1.0" encoding="UTF-8"?><xfdf xmlns="http://ns.adobe.com/xfdf/" xml:space="preserve"><annots>"#,
            "</annots></xfdf>",
        )
    };
    let mut out = String::from(head);
    // The reader also counts the document that the two elements above are in.
    let mut count = 3;
    for item in items {
        count += nodes(item);
        if !fdf && count > MAX_XFDF_NODES {
            return Err(bad());
        }
        write(&mut out, item);
        if out.len() > MAX_BYTES - 100 {
            return Err(bad());
        }
    }
    out.push_str(tail);
    Ok(out.into_bytes())
}

fn write_fdf(out: &mut String, item: &Item) {
    let mark = &item.mark;
    let list = |v: &[[f64; 2]]| numbers(v.iter().flatten().copied(), " ");
    let color = |c: [u8; 3]| numbers(c.into_iter().map(|v| f64::from(v) / 255.), " ");
    let subtype = match (mark.kind, &item.drawing) {
        (MarkKind::Other, Some(d)) if d.closed => "Polygon",
        (MarkKind::Other, _) => "PolyLine",
        (kind, _) => std::str::from_utf8(kind.subtype()).unwrap(),
    };
    write!(
        out,
        "<< /Type /Annot /Subtype /{subtype} /Page {} /Rect [{}] /C [{}] /T {} /Contents {}",
        item.page,
        numbers(item.frame().into_iter(), " "),
        color(mark.color),
        hex(&mark.author),
        hex(&mark.text),
    )
    .unwrap();
    if !item.name.is_empty() {
        write!(out, " /NM {}", hex(&item.name)).unwrap();
    }
    if !mark.date.is_empty() {
        write!(out, " /M {}", hex(&mark.date)).unwrap();
    }
    if let Some(to) = &item.answers {
        // In FDF the comment is given by its name.
        write!(out, " /IRT {} /RT /R", hex(to)).unwrap();
    }
    if let Some(state) = item.state {
        write!(out, " /StateModel (Review) /State ({})", state.word()).unwrap();
    }
    let flags = match (&item.answers, item.state) {
        (_, Some(_)) => 30,
        (Some(_), None) => 28,
        _ => 4,
    };
    write!(out, " /F {flags}").unwrap();
    if marks_text(mark.kind) {
        let points = numbers(mark.quads.iter().flatten().copied(), " ");
        write!(out, " /QuadPoints [{points}]").unwrap();
    }
    if mark.kind == MarkKind::Stamp {
        let (name, turn) = (typed::stamp_name(&mark.text), typed::turn(&mark.quads[0]));
        write!(out, " /Name /{name} /Rotate {turn}").unwrap();
    }
    if let Some(d) = &item.drawing {
        let (width, opacity) = (d.width, d.opacity);
        write!(out, " /BS << /W {width:.6} /S /S >> /CA {opacity:.6}").unwrap();
        if let Some(fill) = d.fill {
            write!(out, " /IC [{}]", color(fill)).unwrap();
        }
        match mark.kind {
            MarkKind::Ink => {
                let strokes = d.strokes();
                let strokes: Vec<_> = strokes.iter().map(|s| format!("[{}]", list(s))).collect();
                write!(out, " /InkList [{}]", strokes.join(" ")).unwrap();
            }
            MarkKind::Rectangle | MarkKind::Oval => {
                let inset = numbers([d.pad(mark.kind); 4].into_iter(), " ");
                write!(out, " /RD [{inset}]").unwrap();
            }
            MarkKind::Other => write!(out, " /Vertices [{}]", list(&d.points)).unwrap(),
            kind => {
                let end = if kind == MarkKind::Arrow {
                    "ClosedArrow"
                } else {
                    "None"
                };
                write!(out, " /L [{}] /LE [/None /{end}]", list(&d.points)).unwrap();
            }
        }
    }
    out.push_str(" >>\n");
}

fn write_xfdf(out: &mut String, item: &Item) {
    let mark = &item.mark;
    let list = |v: &[[f64; 2]]| {
        let points: Vec<_> = v.iter().map(|p| numbers(p.iter().copied(), ",")).collect();
        points.join(";")
    };
    let color = |[r, g, b]: [u8; 3]| format!("#{r:02X}{g:02X}{b:02X}");
    let tag = match (mark.kind, &item.drawing) {
        (MarkKind::Other, Some(d)) if d.closed => "polygon",
        (MarkKind::Other, _) => "polyline",
        (MarkKind::Ink, _) => "ink",
        (MarkKind::Line | MarkKind::Arrow, _) => "line",
        (MarkKind::Rectangle, _) => "square",
        (MarkKind::Oval, _) => "circle",
        (MarkKind::Stamp, _) => "stamp",
        (kind, _) => TYPES
            .iter()
            .find(|(_, k)| *k == kind)
            .map_or("text", |(tag, _)| *tag),
    };
    let flags = match (&item.answers, item.state) {
        (_, Some(_)) => "hidden,print,nozoom,norotate",
        (Some(_), None) => "print,nozoom,norotate",
        _ => "print",
    };
    write!(
        out,
        r#"<{tag} page="{}" rect="{}" color="{}" flags="{flags}" title="{}""#,
        item.page,
        numbers(item.frame().into_iter(), ","),
        color(mark.color),
        escape(&mark.author),
    )
    .unwrap();
    if !item.name.is_empty() {
        write!(out, r#" name="{}""#, escape(&item.name)).unwrap();
    }
    if !mark.date.is_empty() {
        write!(out, r#" date="{}""#, escape(&mark.date)).unwrap();
    }
    if let Some(to) = &item.answers {
        write!(out, r#" inreplyto="{}" replyType="reply""#, escape(to)).unwrap();
    }
    if let Some(state) = item.state {
        write!(out, r#" statemodel="Review" state="{}""#, state.word()).unwrap();
    }
    if marks_text(mark.kind) {
        let points = numbers(mark.quads.iter().flatten().copied(), ",");
        write!(out, r#" coords="{points}""#).unwrap();
    }
    if mark.kind == MarkKind::Stamp {
        let (name, turn) = (typed::stamp_name(&mark.text), typed::turn(&mark.quads[0]));
        write!(out, r#" icon="{name}" rotation="{turn}""#).unwrap();
    }
    let mut path = String::new();
    if let Some(d) = &item.drawing {
        let (width, opacity) = (d.width, d.opacity);
        write!(out, r#" width="{width:.6}" opacity="{opacity:.6}""#).unwrap();
        if let Some(fill) = d.fill {
            write!(out, r#" interior-color="{}""#, color(fill)).unwrap();
        }
        match mark.kind {
            MarkKind::Ink => {
                path.push_str("<inklist>");
                for stroke in d.strokes() {
                    write!(path, "<gesture>{}</gesture>", list(stroke)).unwrap();
                }
                path.push_str("</inklist>");
            }
            MarkKind::Rectangle | MarkKind::Oval => {
                let inset = numbers([d.pad(mark.kind); 4].into_iter(), ",");
                write!(out, r#" fringe="{inset}""#).unwrap();
            }
            MarkKind::Other => {
                write!(path, "<vertices>{}</vertices>", list(&d.points)).unwrap();
            }
            kind => {
                let (from, to) = (list(&d.points[..1]), list(&d.points[1..]));
                let end = if kind == MarkKind::Arrow {
                    "ClosedArrow"
                } else {
                    "None"
                };
                write!(
                    out,
                    r#" start="{from}" end="{to}" head="None" tail="{end}""#
                )
                .unwrap();
            }
        }
    }
    let text = escape(&mark.text);
    write!(out, "><contents>{text}</contents>{path}</{tag}>").unwrap();
}

fn floats(s: &str, most: usize) -> Option<Vec<f64>> {
    s.split(|c: char| matches!(c, ',' | ';') || c.is_ascii_whitespace())
        .filter(|s| !s.is_empty())
        .take(most)
        .map(|s| s.parse().ok())
        .collect()
}

fn rgb(s: &str) -> Option<[u8; 3]> {
    let s = s.strip_prefix('#')?;
    if s.len() != 6 {
        return None;
    }
    let [_, r, g, b] = u32::from_str_radix(s, 16).ok()?.to_be_bytes();
    Some([r, g, b])
}

/// The path of an XFDF element. `None` when it has none that can be drawn here.
fn xfdf_drawing(n: roxmltree::Node<'_, '_>, tag: &str) -> Option<(MarkKind, StoredDrawing)> {
    let points = |s: &str| Some(pairs(&floats(s, 2 * MAX_POINTS + 2)?));
    let number = |key: &str| n.attribute(key).and_then(|s| s.trim().parse::<f64>().ok());
    let child = |tag: &str| n.children().find(|c| c.has_tag_name(tag));
    let width = number("width").filter(|w| w.is_finite()).unwrap_or(1.);
    let mut starts = Vec::new();
    let (kind, points) = match tag {
        "ink" => {
            let mut path = Vec::new();
            let list = child("inklist")?;
            let gestures = list.children().filter(|c| c.has_tag_name("gesture"));
            // Reading stops with the first point too many.
            for gesture in gestures.take(MAX_POINTS + 1) {
                let room = MAX_POINTS - path.len();
                let stroke = floats(gesture.text().unwrap_or_default(), 2 * (room + 1))?;
                if !append(&mut path, &mut starts, pairs(&stroke)) {
                    return None;
                }
            }
            (MarkKind::Ink, path)
        }
        "line" => {
            let mut ends = points(n.attribute("start")?)?;
            ends.append(&mut points(n.attribute("end")?)?);
            let end = |key: &str| n.attribute(key).unwrap_or_default();
            directed(ends, end("head"), end("tail"))
        }
        "square" | "circle" => {
            let rect = <[f64; 4]>::try_from(floats(n.attribute("rect")?, 5)?).ok()?;
            let inset = n.attribute("fringe").and_then(|s| floats(s, 5));
            let kind = if tag == "square" {
                MarkKind::Rectangle
            } else {
                MarkKind::Oval
            };
            (kind, corners(rect, inset, width))
        }
        "polygon" | "polyline" => (MarkKind::Other, points(child("vertices")?.text()?)?),
        _ => return None,
    };
    let drawing = StoredDrawing {
        points,
        width,
        opacity: number("opacity").filter(|v| v.is_finite()).unwrap_or(1.),
        fill: n.attribute("interior-color").and_then(rgb),
        starts,
        closed: tag == "polygon",
    };
    drawing.usable(kind).map(|drawing| (kind, drawing))
}

fn xfdf(data: &[u8]) -> Option<Vec<Item>> {
    let doc = crate::publication::xml(
        std::str::from_utf8(data)
            .ok()?
            .trim_start_matches('\u{feff}'),
        MAX_XFDF_NODES as u32,
    )
    .ok()?;
    let root = doc.root_element();
    if !root.has_tag_name("xfdf") {
        return None;
    }
    let list = root.children().find(|n| n.has_tag_name("annots"))?;
    let mut rows = vec![];
    for n in list.children().filter(|n| n.is_element()) {
        let tag = n.tag_name().name();
        let text: String = n
            .children()
            .find(|child| child.has_tag_name("contents"))
            .map(|child| {
                child
                    .descendants()
                    .filter(|x| x.is_text())
                    .filter_map(|x| x.text())
                    .collect()
            })
            .unwrap_or_default();
        let answers = n.attribute("inreplyto").map(str::to_owned);
        let model = n.attribute("statemodel");
        let state = n.attribute("state").filter(|_| model == Some("Review"));
        let state = state.and_then(ReviewState::parse_word);
        let decision = model.is_some();
        let mut mark = NewMark {
            kind: MarkKind::Note,
            quads: Vec::new(),
            color: YELLOW,
            text,
            author: n.attribute("title").unwrap_or_default().into(),
            date: n.attribute("date").unwrap_or_default().into(),
        };
        let mut drawing = None;
        let markup = TYPES.iter().find(|(name, _)| *name == tag);
        if answers.is_some() || decision {
            let grouped = n
                .attribute("replyType")
                .is_some_and(|t| t.eq_ignore_ascii_case("group"));
            if grouped || tag != "text" {
                continue;
            }
        } else if let Some(&(_, kind)) = markup {
            mark.kind = kind;
            let coords = n.attribute("coords").filter(|_| marks_text(kind));
            let v = floats(coords.or_else(|| n.attribute("rect"))?, 32769)?;
            mark.quads = if coords.is_some() {
                let (qs, tail) = v.as_chunks::<8>();
                if !tail.is_empty() {
                    return None;
                }
                qs.iter().copied().map(normalize_quad).collect()
            } else {
                let [a, b, c, d] = <[f64; 4]>::try_from(v).ok()?;
                vec![[a, d, c, d, a, b, c, b]]
            };
        } else if tag == "stamp" {
            let icon = n.attribute("icon").unwrap_or_default();
            let Some(words) = typed::stamp_words(icon, &mark.text) else {
                continue;
            };
            let rect = <[f64; 4]>::try_from(floats(n.attribute("rect")?, 5)?).ok()?;
            let degrees = n.attribute("rotation").and_then(|s| s.parse().ok());
            mark.kind = MarkKind::Stamp;
            mark.text = words;
            mark.quads = vec![typed::turned(rect, degrees.unwrap_or(0))];
        } else if let Some((kind, path)) = xfdf_drawing(n, tag) {
            mark.kind = kind;
            drawing = Some(path);
        } else {
            continue;
        }
        if markup.is_none() {
            mark.color = [0; 3];
        }
        if let Some(color) = n.attribute("color") {
            mark.color = rgb(color)?;
        }
        // Only what is read needs one.
        let page = match n.attribute("page") {
            Some(page) => page.parse().ok()?,
            // These are where their comment is.
            None if answers.is_some() || decision => 0,
            None => return None,
        };
        rows.push(Item {
            name: n.attribute("name").unwrap_or_default().into(),
            named: true,
            page,
            answers,
            decision,
            state,
            mark,
            drawing,
        });
        if rows.len() > MAX_ITEMS {
            return None;
        }
    }
    Some(rows)
}

/// A string of an FDF file, empty when there is none. `None` when it is longer than it may be,
/// because half of a text would pass for all of it.
fn fdf_text(d: &HDict<'_>, key: &[u8], most: usize) -> Option<String> {
    let Some(s) = d.get::<HString<'_>>(key) else {
        return Some(String::new());
    };
    let bytes = s.as_bytes();
    (bytes.len() <= most).then(|| decode_text(bytes, most))
}

// FDF omits the PDF cross-reference table. Read dictionary objects in order,
// resolving only references in the annotation array. Never follow file actions.
fn fdf(mut data: &[u8]) -> Option<Vec<Item>> {
    let ctx = ReaderContext::dummy();
    let mut objects = HashMap::new();
    let mut list = None;
    loop {
        let mut r = Reader::new(data);
        r.skip_white_spaces_and_comments();
        data = &data[r.offset()..];
        if data.starts_with(b"trailer") {
            break;
        }
        let mut token = || {
            let end = data.iter().position(u8::is_ascii_whitespace)?;
            let part = &data[..end];
            data = data[end..].trim_ascii_start();
            Some(part)
        };
        let id = std::str::from_utf8(token()?).ok()?.parse::<u32>().ok()?;
        if token()? != b"0" || token()? != b"obj" {
            return None;
        }
        let mut r = Reader::new(data);
        let dict = r.read_with_context::<HDict<'_>>(&ctx)?;
        r.skip_white_spaces_and_comments();
        data = data[r.offset()..].strip_prefix(b"endobj")?;
        if let Some(root) = dict.get::<HDict<'_>>(b"FDF") {
            list = root.get::<HArray<'_>>(b"Annots");
        }
        if objects.insert(id, dict).is_some() || objects.len() > MAX_ITEMS + 1 {
            return None;
        }
    }
    let mut rows = vec![];
    let mut resolved = BTreeSet::new();
    for entry in list?.raw_iter() {
        let d = match entry {
            MaybeRef::Ref(r) if !resolved.insert(r.obj_number) => continue,
            MaybeRef::Ref(r) => objects.get(&r.obj_number)?,
            MaybeRef::NotRef(HObject::Dict(ref d)) => d,
            _ => return None,
        };
        let Some(kind) = d
            .get::<HName<'_>>(b"Subtype")
            .and_then(|s| MarkKind::from_subtype(s.as_ref()))
        else {
            continue;
        };
        let string = |key: &[u8]| fdf_text(d, key, MAX_FDF_META_BYTES);
        // By its name, as the standard says for FDF, or as in a PDF.
        let answers = match d.get_ref(b"IRT") {
            Some(r) => Some(match objects.get(&r.obj_number) {
                Some(to) => fdf_text(to, b"NM", MAX_FDF_META_BYTES)?,
                None => String::new(),
            }),
            None if d.contains_key(b"IRT") => Some(string(b"IRT")?),
            None => None,
        };
        let decision = d.contains_key(b"StateModel");
        let state = if string(b"StateModel")? == "Review" {
            ReviewState::parse_word(&string(b"State")?)
        } else {
            None
        };
        let markup = kind.drawn_here();
        let default = if markup { YELLOW } else { [0; 3] };
        let mut mark = NewMark {
            kind,
            quads: Vec::new(),
            color: read_color(d).unwrap_or(default),
            text: fdf_text(d, b"Contents", MAX_CONTENTS_BYTES)?,
            author: string(b"T")?,
            date: string(b"M")?,
        };
        let mut drawing = None;
        if answers.is_some() || decision {
            let grouped = d
                .get::<HName<'_>>(b"RT")
                .is_some_and(|n| n.as_ref() == b"Group");
            if grouped || kind != MarkKind::Note {
                continue;
            }
        } else if markup {
            mark.quads = read_quads(d, kind);
        } else if let Some((kind, path)) = drawing::read(d) {
            mark.kind = kind;
            drawing = Some(path);
        } else {
            let stamp = d
                .get::<HName<'_>>(b"Subtype")
                .is_some_and(|n| n.as_ref() == b"Stamp");
            let icon = d.get::<HName<'_>>(b"Name");
            let icon = icon.as_ref().map_or("", |n| n.as_str());
            let words = typed::stamp_words(icon, &mark.text).filter(|_| stamp);
            let quads = read_quads(d, MarkKind::Note);
            let (Some(words), false) = (words, quads.is_empty()) else {
                continue;
            };
            let degrees = d.get::<i32>(b"Rotate").unwrap_or(0);
            mark.kind = MarkKind::Stamp;
            mark.text = words;
            mark.quads = vec![typed::turned(quads_bounds(&quads), degrees)];
        }
        // Only what is read needs one.
        let page = if d.contains_key(b"Page") {
            usize::try_from(d.get::<i32>(b"Page")?).ok()?
        } else if answers.is_some() || decision {
            // These are where their comment is.
            0
        } else {
            return None;
        };
        rows.push(Item {
            name: string(b"NM")?,
            named: true,
            page,
            answers,
            decision,
            state,
            mark,
            drawing,
        });
        if rows.len() > MAX_ITEMS {
            return None;
        }
    }
    Some(rows)
}

/// Merge a complete batch as one undoable edit, ignoring annotations already present. Returns how
/// many comments, replies and decisions about earlier comments are new.
pub fn import(edit: &mut EditSession, data: &[u8]) -> Result<usize> {
    let input_size = data.len();
    let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
    let format = if data.starts_with(b"%FDF-") {
        "fdf"
    } else if data.trim_ascii_start().starts_with(b"{") {
        "annot.json"
    } else {
        "xfdf"
    };
    traced(format, "import", || {
        if input_size > MAX_BYTES {
            return Err(bad());
        }
        let rows = match format {
            "fdf" => fdf(data),
            "annot.json" => web::parse(edit.live_document()?.as_ref(), data),
            _ => xfdf(data),
        }
        .ok_or_else(bad)?;
        merge(edit, &rows)
    })
}

/// What an answer in the file is about, by its name: the comment itself, or the first of its
/// thread. Decisions in between count for neither. `None` for a circle.
fn climb<'a>(file: &HashMap<&str, &'a Item>, answer: &'a Item, first: bool) -> Option<&'a str> {
    let mut to = answer.answers.as_deref()?;
    for _ in 0..DEEPEST {
        let up = file.get(to).filter(|up| first || up.decision);
        match up.and_then(|up| up.answers.as_deref()) {
            Some(next) => to = next,
            None => return Some(to),
        }
    }
    None
}

/// Add a comment to a staged copy of the session.
fn place(staged: &mut EditSession, item: &Item, name: Option<String>) -> Result<MarkId> {
    let mut mark = item.mark.clone();
    mark.author = plain(&mark.author);
    let (mut size, mut path) = (None, None);
    if let Some(drawing) = &item.drawing {
        path = Some(drawing.clone().fit(&mut mark)?);
    } else if mark.kind == MarkKind::Stamp {
        if cfg!(feature = "write-text") {
            size = typed::size_in(&mark.quads[0], &mark.text)
                .and_then(|fitting| typed::label(&mut mark, fitting))
                .ok();
        }
        if size.is_none() {
            // Without its letters it is still a stamp that says what it says.
            tracing::debug!("imported a stamp without its letters");
            mark.text = clean_text(&mark.text);
        }
    }
    let added = Added {
        id: 0,
        source: 0,
        page: 0,
        mark,
        art: None,
        typed: size,
        drawing: path,
        measurement: None,
        answers: None,
        state: None,
        file: None,
        name,
    };
    staged.put(item.page, added, false)
}

fn merge(edit: &mut EditSession, rows: &[Item]) -> Result<usize> {
    if rows.is_empty() {
        return Err(bad());
    }
    let (old, capped) = edit.marks();
    if capped {
        return Err(bad());
    }
    let first = |item: &&Item| item.answers.is_none() && !item.decision;
    if rows
        .iter()
        .any(|item| item.mark.text.chars().count() > MAX_MARK_TEXT)
        || rows
            .iter()
            .filter(first)
            .any(|item| item.page >= edit.page_count() || !item.sound())
    {
        return Err(bad());
    }

    // What is there already, by its looks and by its name.
    let mut names = Names::default();
    let mut there: HashMap<String, MarkId> = HashMap::new();
    let mut seen: HashMap<Key, Known<Vec<f64>>> = HashMap::new();
    let mut said: HashMap<(MarkId, String, String, String), Known<()>> = HashMap::new();
    // The first comment of the thread of each reply, and the place of every first comment.
    let mut heads: HashMap<MarkId, MarkId> = HashMap::new();
    let mut frames: HashMap<MarkId, [f64; 4]> = HashMap::new();
    let mut decided: HashSet<MarkId> = HashSet::new();
    let answer = |head: MarkId, mark: &NewMark| {
        let (author, text) = (plain(&mark.author), clean_text(&mark.text));
        (head, author, text, plain(&mark.date))
    };
    for (m, item) in old.iter().zip(describe(edit, &old)?) {
        if m.state != ReviewState::None {
            decided.insert(m.id);
        }
        let Some(item) = item else { continue };
        names.take(&item.name);
        let own = Own::of(&item);
        frames.insert(m.id, quads_bounds(&m.quads));
        if let Some(head) = m.answers {
            heads.insert(m.id, head);
            let alike = said.entry(answer(head, &item.mark)).or_default();
            alike.push(((), own, m.id));
        } else {
            let (key, coords) = item.identity();
            seen.entry(key).or_default().push((coords, own, m.id));
        }
        // A web annotation names it by its identifier.
        there.entry(web::iri(&item.name)).or_insert(m.id);
        there.entry(item.name).or_insert(m.id);
    }
    // Empty, and not `None`, for what has none: it is not from here.
    let mut own_name = |own: &Option<Own>| {
        let own = own.as_ref().map(|own| names.take(&own.name));
        Some(own.unwrap_or_default())
    };

    // Nothing changes until all of it is accepted.
    edit.ensure_base_editable("add comments")?;
    let mut staged = edit.with_marks(Arc::clone(&edit.current.marks));
    let mut file: HashMap<&str, &Item> = HashMap::new();
    let mut ids: HashMap<&str, MarkId> = HashMap::new();
    let mut fresh: HashSet<MarkId> = HashSet::new();
    let mut claimed: HashMap<MarkId, String> = HashMap::new();
    for item in rows.iter().filter(|item| !item.name.is_empty()) {
        file.entry(&item.name).or_insert(item);
    }
    for item in rows.iter().filter(first) {
        let (key, coords) = item.identity();
        let own = Own::of(item);
        let alike = seen.entry(key).or_default();
        let same = find_same(alike, own.as_ref(), &mut claimed, |known| {
            let mut both = known.iter().zip(&coords);
            both.all(|(a, b)| (a - b).abs() < NEAR)
        });
        let id = match same {
            Some(id) => id,
            None => {
                let id = place(&mut staged, item, own_name(&own))?;
                if let Some(own) = &own {
                    claimed.insert(id, own.iri.clone());
                }
                alike.push((coords, own, id));
                frames.insert(id, item.frame());
                fresh.insert(id);
                id
            }
        };
        if !item.name.is_empty() {
            ids.entry(&item.name).or_insert(id);
        }
    }
    for item in rows
        .iter()
        .filter(|item| item.answers.is_some() && !item.decision)
    {
        let to = climb(&file, item, true);
        let to = to.and_then(|to| ids.get(to).or_else(|| there.get(base(to))));
        // An answer to a comment that is nowhere has no place.
        let Some(&to) = to else { continue };
        let head = heads.get(&to).copied().unwrap_or(to);
        let known = answer(head, &item.mark);
        let own = Own::of(item);
        let alike = said.entry(known.clone()).or_default();
        let id = match find_same(alike, own.as_ref(), &mut claimed, |()| true) {
            Some(id) => id,
            None => {
                staged.ensure_markable(head.source)?;
                let frame = frames.get(&head).copied().ok_or_else(bad)?;
                let (_, author, text, _) = &known;
                let mark = threads::beside(frame, text.clone(), author, &item.mark.date);
                let new = staged.push_answer(head, None, mark, own_name(&own));
                let id = MarkId {
                    mark: MarkRef::New(new),
                    ..head
                };
                if let Some(own) = &own {
                    claimed.insert(id, own.iri.clone());
                }
                alike.push(((), own, id));
                heads.insert(id, head);
                frames.insert(id, frame);
                fresh.insert(id);
                id
            }
        };
        if !item.name.is_empty() {
            ids.entry(&item.name).or_insert(id);
        }
    }
    if old.len() + fresh.len() > MAX_LISTED_MARKS {
        return Err(bad());
    }
    let mut count = fresh.len();
    // The last word of each person about a comment, in the order they spoke.
    let mut decisions: BTreeMap<MarkId, Vec<(String, ReviewState, &str)>> = BTreeMap::new();
    for item in rows.iter().filter(|item| item.decision) {
        let Some(state) = item.state else { continue };
        let to = climb(&file, item, false);
        let to = to.and_then(|to| ids.get(to).or_else(|| there.get(base(to))));
        let Some(&to) = to else { continue };
        // What was decided here stands.
        if decided.contains(&to) {
            continue;
        }
        let author = plain(&item.mark.author).trim().to_owned();
        let all = decisions.entry(to).or_default();
        all.retain(|(other, ..)| *other != author);
        all.push((author, state, item.mark.date.as_str()));
    }
    for (to, all) in decisions {
        // Who took a decision back says nothing about those of others.
        let mut all = all.into_iter().rev();
        let Some((author, state, date)) = all.find(|(_, state, _)| *state != ReviewState::None)
        else {
            continue;
        };
        staged.ensure_markable(to.source)?;
        let frame = frames.get(&to).copied().ok_or_else(bad)?;
        let mark = threads::beside(frame, state.sentence(&author), &author, date);
        staged.push_answer(to, Some(state), mark, None);
        count += usize::from(!fresh.contains(&to));
    }
    if count > 0 {
        edit.adopt(staged);
    }
    tracing::debug!(count, "imported comments");
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indirect_fdf_annotation_is_read_once() {
        let bytes=b"%FDF-1.2\n1 0 obj\n<< /FDF << /Annots [2 0 R 2 0 R] >> >>\nendobj\n2 0 obj\n<< /Subtype /Text /Page 0 /Rect [0 0 10 10] /Contents (review) >>\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF";
        let rows = fdf(bytes).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].mark.text, "review");
    }

    #[test]
    fn multiple_lines_and_markup_color() {
        let bytes=br##"<xfdf><annots><highlight page="2" color="#1030FF" coords="0,10,20,10,0,0,20,0,0,30,20,30,0,20,20,20"/></annots></xfdf>"##;
        let rows = xfdf(bytes).unwrap();
        assert_eq!(rows[0].page, 2);
        assert_eq!(rows[0].mark.quads.len(), 2);
        assert_eq!(rows[0].mark.color, [16, 48, 255]);
    }
}
