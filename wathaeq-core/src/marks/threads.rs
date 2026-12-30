// SPDX-License-Identifier: MPL-2.0
//! Replies to comments and what was decided about them, as the PDF standard describes: both are
//! notes of their own that name the comment they answer (`/IRT`).

use super::{
    clean_text, contents_room, quads_bounds, read_links, read_page, Added, EditSession, Existing,
    Mark, MarkId, MarkKind, MarkRef, Marks, NewMark,
};
use crate::error::{Error, Result};
use crate::writer::{PdfBuilder, PdfVal};
use hayro_syntax::object::{Dict as HDict, Name as HName};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

/// What was decided about a comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ReviewState {
    /// Nothing, or a decision that was taken back.
    #[default]
    None,
    /// The comment is right.
    Accepted,
    /// The comment is not followed.
    Rejected,
    /// The comment no longer matters.
    Cancelled,
    /// The work it asked for is done.
    Completed,
}

impl ReviewState {
    pub(super) fn word(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Accepted => "Accepted",
            Self::Rejected => "Rejected",
            Self::Cancelled => "Cancelled",
            Self::Completed => "Completed",
        }
    }

    /// What the note of a decision says.
    pub(super) fn sentence(self, author: &str) -> String {
        match author {
            "" => self.word().to_string(),
            author => format!("{} set by {author}", self.word()),
        }
    }

    /// What a file says, unless no reader knows it.
    pub(super) fn parse_word(word: &str) -> Option<Self> {
        [
            Self::None,
            Self::Accepted,
            Self::Rejected,
            Self::Cancelled,
            Self::Completed,
        ]
        .into_iter()
        .find(|s| s.word() == word)
    }
}

/// Longest chain of answers followed. Beyond that, a reply stands on its own.
const DEEPEST: usize = 256;

/// A decision read from the file.
pub(super) struct Decision {
    pub(super) object: Option<u32>,
    pub(super) answers: Option<u32>,
    /// `None` for the check mark one person gives a comment for themselves, and for what is not
    /// known here.
    state: Option<ReviewState>,
    author: String,
}

impl Decision {
    pub(super) fn read(
        object: Option<u32>,
        dict: &HDict<'_>,
        text: impl Fn(&[u8]) -> String,
    ) -> Self {
        Self {
            object,
            answers: dict.get_ref(b"IRT").map(|r| r.obj_number),
            state: (text(b"StateModel") == "Review")
                .then(|| ReviewState::parse_word(&text(b"State")))
                .flatten(),
            author: text(b"T"),
        }
    }
}

/// The last decision of each person about one comment, in the order they were made.
#[derive(Clone, Default)]
struct Said<'a>(Vec<(&'a str, ReviewState)>);

impl<'a> Said<'a> {
    fn say(&mut self, author: &'a str, state: ReviewState) {
        self.0.retain(|(a, _)| *a != author);
        self.0.push((author, state));
    }

    /// The one that counts. Someone who took a decision back says nothing about the others.
    fn last(&self) -> Option<(&'a str, ReviewState)> {
        self.0
            .iter()
            .rev()
            .find(|(_, s)| *s != ReviewState::None)
            .copied()
    }

    fn of(&self, author: &str) -> ReviewState {
        let own = self.0.iter().find(|(a, _)| *a == author);
        own.map_or(ReviewState::None, |(_, s)| *s)
    }
}

/// What an annotation of the page names, whatever kind it is.
pub(super) struct Link {
    index: usize,
    object: Option<u32>,
    answers: Option<u32>,
    grouped: bool,
    decision: bool,
    popup: Option<u32>,
    /// The comment this is the pop-up window of.
    parent: Option<u32>,
}

impl Link {
    pub(super) fn read(index: usize, object: Option<u32>, dict: &HDict<'_>) -> Self {
        let name = |key: &[u8]| dict.get::<HName<'_>>(key);
        let number = |key: &[u8]| dict.get_ref(key).map(|r| r.obj_number);
        Self {
            index,
            object,
            answers: number(b"IRT"),
            grouped: name(b"RT").is_some_and(|n| n.as_ref() == b"Group"),
            decision: dict.contains_key(b"StateModel"),
            popup: number(b"Popup"),
            parent: name(b"Subtype")
                .filter(|n| n.as_ref() == b"Popup")
                .and_then(|_| number(b"Parent")),
        }
    }
}

/// Every entry that goes when those at `deleted` do, themselves included: whatever answers them,
/// also through a decision or a hidden comment, and their pop-up windows. The list and the save
/// both go by this.
pub(super) fn taken_along(links: &[Link], deleted: &BTreeSet<usize>) -> BTreeSet<usize> {
    let mut answering: HashMap<u32, Vec<&Link>> = HashMap::new();
    for link in links {
        // An entry can be there twice, so it follows its own object as well.
        for to in [link.object, link.answers, link.parent]
            .into_iter()
            .flatten()
        {
            answering.entry(to).or_default().push(link);
        }
    }
    let mut found = deleted.clone();
    let mut next: Vec<&Link> = links.iter().filter(|l| found.contains(&l.index)).collect();
    while let Some(link) = next.pop() {
        for gone in [link.object, link.popup].into_iter().flatten() {
            for more in answering.remove(&gone).unwrap_or_default() {
                if found.insert(more.index) {
                    next.push(more);
                }
            }
        }
    }
    found
}

/// What an object of the page is, when following answers.
enum Stop {
    Listed(usize),
    Decision,
    Hidden,
}

/// Who answers whom on one page of the file.
pub(super) struct Threads<'a> {
    comments: &'a [Existing],
    decisions: &'a [Decision],
    /// What an object number stands for, with what it answers.
    links: HashMap<u32, (Stop, Option<u32>)>,
}

impl<'a> Threads<'a> {
    pub(super) fn new(comments: &'a [Existing], decisions: &'a [Decision], links: &[Link]) -> Self {
        let listed: HashSet<usize> = comments.iter().map(|e| e.index).collect();
        let links = links
            .iter()
            .filter_map(|l| {
                let stop = if listed.contains(&l.index) {
                    Stop::Listed(l.index)
                } else if l.decision {
                    Stop::Decision
                } else {
                    Stop::Hidden
                };
                let up = l.answers.filter(|_| l.decision || !l.grouped);
                Some((l.object?, (stop, up)))
            })
            .collect();
        Self {
            comments,
            decisions,
            links,
        }
    }

    /// Follow answers up from object `from`, to the next comment or to the first one that is
    /// listed. Decisions in between count for neither. A circle leads nowhere.
    fn climb(&self, from: Option<u32>, first: bool) -> Option<usize> {
        let (mut at, mut found) = (from, None);
        for _ in 0..DEEPEST {
            let Some((stop, up)) = at.and_then(|n| self.links.get(&n)) else {
                return found;
            };
            match stop {
                Stop::Listed(index) => found = Some(*index),
                Stop::Decision => {}
                // What was decided about a hidden comment says nothing about the one above it.
                Stop::Hidden if !first => return None,
                Stop::Hidden => {}
            }
            if found.is_some() && !first {
                return found;
            }
            at = *up;
        }
        None
    }

    /// The first comment of the thread that `comment` is a reply in.
    pub(super) fn start(&self, comment: &Existing) -> Option<usize> {
        self.climb(comment.reply_to(), true)
            .filter(|i| *i != comment.index)
    }

    /// What was decided about each comment.
    fn decided(&self) -> HashMap<usize, Said<'a>> {
        let mut out: HashMap<usize, Said<'a>> = HashMap::new();
        for d in self.decisions {
            if let (Some(state), Some(index)) = (d.state, self.climb(d.answers, false)) {
                out.entry(index).or_default().say(&d.author, state);
            }
        }
        out
    }

    /// What a new decision of `author` answers: their last one, or else the comment.
    fn decision_of(&self, index: usize, author: &str) -> Option<u32> {
        let own = |d: &&Decision| {
            d.state.is_some() && d.author == author && self.climb(d.answers, false) == Some(index)
        };
        self.decisions.iter().rev().find(own)?.object
    }

    /// Fill in what the marks of the page, listed in the file's order, say about each other,
    /// and put replies after the comment they answer.
    pub(super) fn arrange(
        &self,
        marks: &Marks,
        page: (usize, usize),
        list: Vec<Mark>,
    ) -> Vec<Mark> {
        let decided = self.decided();
        let starts: HashMap<usize, usize> = self
            .comments
            .iter()
            .filter_map(|e| Some((e.index, self.start(e)?)))
            .collect();
        let new: Vec<&Added> = marks
            .added
            .iter()
            .filter(|a| (a.source, a.page) == page)
            .collect();
        let mut firsts: Vec<Mark> = Vec::new();
        let mut place: HashMap<MarkRef, usize> = HashMap::new();
        let mut replies: Vec<(MarkRef, Mark)> = Vec::new();
        let there: Vec<MarkRef> = list.iter().map(|m| m.id.mark).collect();
        for mut mark in list {
            let to = match mark.id.mark {
                MarkRef::Existing(i) => starts.get(&i).map(|to| MarkRef::Existing(*to)),
                MarkRef::New(n) => new.iter().find(|a| a.id == n).and_then(|a| a.answers),
            };
            let said = said(&decided, new.iter().copied(), mark.id.mark);
            if let Some((author, state)) = said.last() {
                (mark.state, mark.state_by) = (state, author.to_string());
            }
            match to.filter(|to| there.contains(to)) {
                Some(to) => {
                    mark.answers = Some(MarkId {
                        mark: to,
                        ..mark.id
                    });
                    // It is not drawn on the page.
                    mark.can_recolor = false;
                    replies.push((to, mark));
                }
                None => {
                    place.insert(mark.id.mark, firsts.len());
                    firsts.push(mark);
                }
            }
        }
        if replies.is_empty() {
            return firsts;
        }
        let mut threads: Vec<Vec<Mark>> = firsts.into_iter().map(|m| vec![m]).collect();
        for (to, mark) in replies {
            match place.get(&to) {
                Some(&i) => threads[i].push(mark),
                None => threads.push(vec![mark]),
            }
        }
        threads.into_iter().flatten().collect()
    }
}

/// What was decided about `mark`, in the file and since.
fn said<'m>(
    decided: &HashMap<usize, Said<'m>>,
    new: impl Iterator<Item = &'m Added>,
    mark: MarkRef,
) -> Said<'m> {
    let mut said = match mark {
        MarkRef::Existing(i) => decided.get(&i).cloned().unwrap_or_default(),
        MarkRef::New(_) => Said::default(),
    };
    for a in new.filter(|a| a.answers == Some(mark)) {
        if let Some(state) = a.state {
            said.say(&a.mark.author, state);
        }
    }
    said
}

/// Write a reply or a decision. `to` is what it answers.
pub(super) fn annotation(
    added: &Added,
    to: (u32, u16),
    page: (u32, u16),
    builder: &mut PdfBuilder,
) -> Result<PdfVal> {
    let mark = &added.mark;
    let rect = quads_bounds(&mark.quads);
    // Readers show it with its comment. An empty picture keeps the others from drawing an icon
    // over the page.
    let ap = builder.try_add_object(PdfVal::Stream {
        dict: vec![
            (b"Type".to_vec(), PdfVal::name(b"XObject")),
            (b"Subtype".to_vec(), PdfVal::name(b"Form")),
            (b"BBox".to_vec(), PdfVal::rect(0.0, 0.0, 1.0, 1.0)),
        ],
        data: Vec::new(),
    })?;
    // Printed, never zoomed or turned. A decision is hidden as well.
    let flags = if added.state.is_some() { 30 } else { 28 };
    let mut d = PdfVal::Dict(vec![
        (b"Type".to_vec(), PdfVal::name(b"Annot")),
        (b"Subtype".to_vec(), PdfVal::name(b"Text")),
        (
            b"Rect".to_vec(),
            PdfVal::rect(rect[0], rect[1], rect[2], rect[3]),
        ),
        (b"IRT".to_vec(), PdfVal::Ref(to.0, to.1)),
        (b"RT".to_vec(), PdfVal::name(b"R")),
        (b"F".to_vec(), PdfVal::Int(flags)),
        (b"P".to_vec(), PdfVal::Ref(page.0, page.1)),
        (b"Name".to_vec(), PdfVal::name(b"Comment")),
        (b"Contents".to_vec(), PdfVal::text_str(&mark.text)),
        (
            b"AP".to_vec(),
            PdfVal::Dict(vec![(b"N".to_vec(), PdfVal::obj_ref(ap))]),
        ),
    ]);
    let name = added.plain_name();
    if !name.is_empty() {
        d.dict_set(b"NM", PdfVal::text_str(&name));
    }
    if let Some(state) = added.state {
        d.dict_set(b"StateModel", PdfVal::text_str("Review"));
        d.dict_set(b"State", PdfVal::text_str(state.word()));
    }
    if !mark.author.is_empty() {
        d.dict_set(b"T", PdfVal::text_str(&mark.author));
    }
    if !mark.date.is_empty() {
        d.dict_set(b"M", PdfVal::text_str(&mark.date));
        d.dict_set(b"CreationDate", PdfVal::text_str(&mark.date));
    }
    Ok(d)
}

/// The object a reply or a decision names. A comment that is written inside the page gets an
/// object of its own first.
pub(super) fn target(
    added: &Added,
    items: &mut [Option<PdfVal>],
    written: &HashMap<u64, u32>,
    threads: &Threads<'_>,
    builder: &mut PdfBuilder,
) -> Result<Option<(u32, u16)>> {
    let gone = || Error::InvalidPdf("the comment is no longer in the page".into());
    let index = match added.answers {
        None => return Ok(None),
        Some(MarkRef::New(n)) => {
            return Ok(Some((*written.get(&n).ok_or_else(gone)?, 0)));
        }
        Some(MarkRef::Existing(index)) => index,
    };
    let own = added
        .state
        .and_then(|_| threads.decision_of(index, &added.mark.author));
    if let Some(own) = own {
        let same = items.iter().flatten().find_map(|v| match v {
            PdfVal::Ref(n, g) if *n == own => Some((*n, *g)),
            _ => None,
        });
        if same.is_some() {
            return Ok(same);
        }
    }
    let slot = items.get_mut(index).ok_or_else(gone)?;
    match slot {
        Some(PdfVal::Ref(n, g)) => Ok(Some((*n, *g))),
        Some(PdfVal::Dict(_)) => {
            let dict = slot.take().ok_or_else(gone)?;
            let id = builder.try_add_object(dict)?;
            *slot = Some(PdfVal::obj_ref(id));
            Ok(Some((id, 0)))
        }
        _ => Err(gone()),
    }
}

impl EditSession {
    /// Answer a comment as an undoable edit. An answer to a reply joins the same thread.
    pub fn add_reply(
        &mut self,
        id: MarkId,
        text: &str,
        author: &str,
        date: &str,
    ) -> Result<MarkId> {
        let to = self.discussed(id)?;
        let to = to.answers.unwrap_or(to.id);
        let text = clean_text(text);
        let new = self.answer(to, None, text, author, date)?;
        Ok(MarkId {
            mark: MarkRef::New(new),
            ..to
        })
    }

    /// Say what was decided about a comment, as an undoable edit. Returns whether that is new. It
    /// is also new when somebody else had decided the same. Taking one's own decision back leaves
    /// those of others.
    pub fn set_review_state(
        &mut self,
        id: MarkId,
        state: ReviewState,
        author: &str,
        date: &str,
    ) -> Result<bool> {
        self.discussed(id)?;
        let author = author.trim();
        if self.stands(id, state, author) {
            return Ok(false);
        }
        self.answer(id, Some(state), state.sentence(author), author, date)?;
        // A decision that was never saved is replaced. When that brings the earlier one back,
        // nothing has to be written.
        let new = self.next_mark_id - 1;
        let before = {
            let marks = Arc::make_mut(&mut self.current.marks);
            marks.added.retain(|a| {
                a.id == new
                    || a.state.is_none()
                    || a.answers != Some(id.mark)
                    || a.mark.author != author
                    || (a.source, a.page) != (id.source, id.page)
            });
            marks.added.pop()
        };
        let back = self.stands(id, state, author);
        if let Some(added) = before.filter(|_| !back) {
            Arc::make_mut(&mut self.current.marks).added.push(added);
        }
        Ok(true)
    }

    /// Whether this is what `author` says about the comment now, and the last word on it.
    fn stands(&self, id: MarkId, state: ReviewState, author: &str) -> bool {
        let mut room = contents_room(self.limits);
        let (comments, decisions) = read_page(&self.sources[id.source], id.page, &mut room);
        let links = read_links(&self.sources[id.source], id.page);
        let decided = Threads::new(&comments, &decisions, &links).decided();
        let new = self.current.marks.added.iter();
        let new = new.filter(|a| (a.source, a.page) == (id.source, id.page));
        let said = said(&decided, new, id.mark);
        said.of(author) == state
            && (state == ReviewState::None || said.last() == Some((author, state)))
    }

    fn discussed(&self, id: MarkId) -> Result<Mark> {
        self.find_mark(id)
            .filter(|m| m.kind != MarkKind::Signature)
            .ok_or_else(|| Error::InvalidPdf("that comment no longer exists".into()))
    }

    fn answer(
        &mut self,
        to: MarkId,
        state: Option<ReviewState>,
        text: String,
        author: &str,
        date: &str,
    ) -> Result<u64> {
        let rect = quads_bounds(&self.discussed(to)?.quads);
        self.ensure_base_editable("add comments")?;
        self.ensure_markable(to.source)?;
        self.push_undo_checkpoint();
        let mark = beside(rect, text, author.trim(), date);
        Ok(self.push_answer(to, state, mark, None))
    }

    /// Add a reply or a decision without an undo step of its own.
    pub(super) fn push_answer(
        &mut self,
        to: MarkId,
        state: Option<ReviewState>,
        mark: NewMark,
        name: Option<String>,
    ) -> u64 {
        let id = self.next_mark_id;
        self.next_mark_id += 1;
        Arc::make_mut(&mut self.current.marks).added.push(Added {
            id,
            source: to.source,
            page: to.page,
            mark,
            art: None,
            typed: None,
            drawing: None,
            measurement: None,
            answers: Some(to.mark),
            file: None,
            state,
            name,
        });
        id
    }
}

/// The note of a reply or a decision, at the place of the comment it is about.
pub(super) fn beside(
    [x0, y0, x1, y1]: [f64; 4],
    text: String,
    author: &str,
    date: &str,
) -> NewMark {
    NewMark {
        kind: MarkKind::Note,
        quads: vec![[x0, y1, x1, y1, x0, y0, x1, y0]],
        color: [255, 226, 102],
        text,
        author: author.into(),
        date: date.into(),
    }
}
