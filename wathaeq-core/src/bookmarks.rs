// SPDX-License-Identifier: MPL-2.0
//! Changing the outline: new titles, other names, another order, and titles that go away.
//!
//! The changed outline is a list in reading order with a depth for each title, like the one a
//! reader shows. A title of the file is known by its object, so whatever else it holds (a web
//! address, a colour, a view) is written again as it was.

use crate::error::{Error, Result};
use crate::pack::{Pack, Reader};
use crate::pages::{ensure_not_truncated, forest_ids, EditSession, OutlineTreeNode};
use crate::writer::PdfVal;
use hayro_syntax::object::ObjectIdentifier;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// The longest title that can be given.
const MAX_TITLE: usize = 1_000;

/// Where to move a title.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BookmarkMove {
    /// Before the title above it on the same level.
    Up,
    /// After the title below it on the same level.
    Down,
    /// Under the title above it.
    In,
    /// Out of the title it is under, to stand after it.
    Out,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Origin {
    /// A title of the file that was opened.
    File(ObjectIdentifier),
    /// One made here, for a page and a place on it in the page's own units.
    New { slot: u64, at: Option<(f32, f32)> },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Entry {
    origin: Origin,
    /// Another name than in the file.
    title: Option<String>,
    depth: usize,
}

packed!(enum Origin { 0: File { 0: id }, 1: New { slot: slot, at: at } });
packed!(struct Entry { origin, title, depth });

impl Pack for ObjectIdentifier {
    fn pack(&self, out: &mut Vec<u8>) {
        self.obj_number.pack(out);
        self.gen_number.pack(out);
    }

    fn unpack(from: &mut Reader<'_>) -> Option<Self> {
        Some(Self::new(u32::unpack(from)?, i32::unpack(from)?))
    }
}

/// One line without control characters, and not endless.
fn clean(title: &str) -> Result<String> {
    let title: String = title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_TITLE)
        .collect();
    if title.is_empty() {
        return Err(Error::InvalidPdf("a bookmark needs a title".into()));
    }
    Ok(title)
}

/// The position after the last title under the one at `index`.
fn end_of(entries: &[Entry], index: usize) -> usize {
    let depth = entries[index].depth;
    let under = entries[index + 1..].iter().take_while(|e| e.depth > depth);
    index + 1 + under.count()
}

/// Those of `entries` that still lead somewhere. What was under one that went away moves up a
/// level.
fn alive(entries: &[Entry], lives: impl Fn(&Entry) -> bool) -> Vec<Entry> {
    let mut gone: Vec<usize> = Vec::new();
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        while gone.last().is_some_and(|d| *d >= entry.depth) {
            gone.pop();
        }
        if lives(entry) {
            let mut entry = entry.clone();
            entry.depth -= gone.len();
            out.push(entry);
        } else {
            gone.push(entry.depth);
        }
    }
    out
}

fn flat(forest: Vec<OutlineTreeNode>, into: &mut HashMap<ObjectIdentifier, OutlineTreeNode>) {
    for mut node in forest {
        flat(std::mem::take(&mut node.children), into);
        if let Some(id) = node.id {
            into.insert(id, node);
        }
    }
}

fn nest(
    nodes: &mut std::iter::Peekable<std::vec::IntoIter<(usize, OutlineTreeNode)>>,
    depth: usize,
) -> Vec<OutlineTreeNode> {
    let mut out = Vec::new();
    while let Some((at, mut node)) = nodes.next_if(|(d, _)| *d >= depth) {
        node.children = nest(nodes, at + 1);
        out.push(node);
    }
    out
}

/// The outline of the file, with its titles as `entries` say. `page` finds a page by its slot.
pub(crate) fn arrange(
    forest: Vec<OutlineTreeNode>,
    entries: &[Entry],
    page: impl Fn(u64) -> Option<(u32, u16)>,
) -> Vec<OutlineTreeNode> {
    let mut known = HashMap::new();
    flat(forest, &mut known);
    let entries = alive(entries, |e| match e.origin {
        Origin::File(id) => known.contains_key(&id),
        Origin::New { slot, .. } => page(slot).is_some(),
    });
    let mut nodes = Vec::with_capacity(entries.len());
    for entry in entries {
        let title = entry.title.as_deref().map(PdfVal::text_str);
        let node = match entry.origin {
            Origin::File(id) => known.remove(&id).map(|mut node| {
                if let Some(title) = title {
                    node.title = title;
                }
                node
            }),
            Origin::New { slot, at } => page(slot).map(|(num, gen)| {
                let mut dest = vec![PdfVal::Ref(num, gen)];
                match at {
                    Some((x, y)) => dest.extend([
                        PdfVal::name(b"XYZ"),
                        PdfVal::Real(f64::from(x)),
                        PdfVal::Real(f64::from(y)),
                        PdfVal::Int(0),
                    ]),
                    None => dest.push(PdfVal::name(b"Fit")),
                }
                OutlineTreeNode::to_place(title.unwrap_or(PdfVal::Null), PdfVal::Array(dest))
            }),
        };
        nodes.extend(node.map(|node| (entry.depth, node)));
    }
    nest(&mut nodes.into_iter().peekable(), 0)
}

impl EditSession {
    /// The titles as [`EditSession::live_document`] shows them, one for each of its outline.
    fn bookmarks_now(&self) -> Result<Vec<Entry>> {
        let encryption = &self.sources[0].security_report().encryption;
        // Bit 4 allows changes, and bit 11 allows changing the pages and the outline.
        let allowed = encryption.binding().is_none_or(|p| p & (8 | 1024) != 0);
        if !allowed {
            return Err(Error::EncryptionUnsupported(
                "the author of this file does not allow its bookmarks to be changed".into(),
            ));
        }
        ensure_not_truncated(&self.sources[0], "change the bookmarks")?;
        if self.sources[0].truncated() {
            return Err(Error::BudgetExceeded(
                "only a part of the bookmarks was read, so they cannot be changed".into(),
            ));
        }
        let in_file = forest_ids(self)?;
        let slots: HashSet<u64> = self.current.pages.iter().map(|p| p.slot_id).collect();
        let mut entries = match &self.current.bookmarks {
            Some(entries) => {
                let known: HashSet<ObjectIdentifier> = in_file.iter().map(|(id, _)| *id).collect();
                alive(entries, |e| match e.origin {
                    Origin::File(id) => known.contains(&id),
                    Origin::New { slot, .. } => slots.contains(&slot),
                })
            }
            None => in_file
                .into_iter()
                .map(|(id, depth)| Entry {
                    origin: Origin::File(id),
                    title: None,
                    depth,
                })
                .collect(),
        };
        // Those of files that were merged in come last.
        let added = self.current.added_bookmarks.iter();
        entries.extend(
            added
                .filter(|(_, slot)| slots.contains(slot))
                .map(|(title, slot)| Entry {
                    origin: Origin::New {
                        slot: *slot,
                        at: None,
                    },
                    title: Some(title.clone()),
                    depth: 0,
                }),
        );
        Ok(entries)
    }

    /// The titles, when there is one at `index`.
    fn bookmarks_with(&self, index: usize) -> Result<Vec<Entry>> {
        let entries = self.bookmarks_now()?;
        if index < entries.len() {
            Ok(entries)
        } else {
            Err(Error::InvalidPdf("there is no such bookmark".into()))
        }
    }

    fn set_bookmarks(&mut self, entries: Vec<Entry>) {
        self.push_undo_checkpoint();
        self.current.added_bookmarks.clear();
        self.current.bookmarks = Some(Arc::new(entries));
    }

    /// Add a title for `page`, and for the place `at` on it in the page's own units. It comes
    /// after the title at `after` and what is under that one, on the same level, or at the end.
    /// Returns where it is in the outline.
    pub fn add_bookmark(
        &mut self,
        after: Option<usize>,
        title: &str,
        page: usize,
        at: Option<(f32, f32)>,
    ) -> Result<usize> {
        let title = clean(title)?;
        let count = self.current.pages.len();
        let slot = self.current.pages.get(page).map(|p| p.slot_id);
        let slot = slot.ok_or(Error::PageOutOfBounds { page, count })?;
        let mut entries = match after {
            Some(index) => self.bookmarks_with(index)?,
            None => self.bookmarks_now()?,
        };
        if entries.len() >= self.limits.max_outline_items {
            return Err(Error::BudgetExceeded("too many bookmarks".into()));
        }
        let (index, depth) = match after {
            Some(i) => (end_of(&entries, i), entries[i].depth),
            None => (entries.len(), 0),
        };
        entries.insert(
            index,
            Entry {
                origin: Origin::New {
                    slot,
                    at: at.filter(|(x, y)| x.is_finite() && y.is_finite()),
                },
                title: Some(title),
                depth,
            },
        );
        self.set_bookmarks(entries);
        Ok(index)
    }

    /// Project a single bookmark edit onto the previous reader snapshot. Page data
    /// stays shared. The edit session remains authoritative for all PDF output.
    /// The caller supplies the same index mapping used for collapsed branches.
    #[tracing::instrument(level="debug", skip_all, fields(pages=previous.page_count()))]
    pub fn bookmark_view(
        &self,
        previous: &crate::Document,
        moved: impl Fn(usize) -> Option<usize>,
    ) -> Option<Arc<crate::Document>> {
        let entries = self.current.bookmarks.as_ref()?;
        let mut was = vec![None; entries.len()];
        for (i, item) in previous.outline().iter().enumerate() {
            if let Some(now) = moved(i) {
                *was.get_mut(now)? = Some(item);
            }
        }
        let pages: HashMap<_, _> = self
            .current
            .pages
            .iter()
            .enumerate()
            .map(|(i, p)| (p.slot_id, i))
            .collect();
        let mut view = previous.without_caches();
        view.outline.clear();
        for (i, entry) in entries.iter().enumerate() {
            let (page, at) = match entry.origin {
                Origin::File(_) => {
                    let old = was[i]?;
                    (old.page, old.at)
                }
                Origin::New { slot, at } => (Some(*pages.get(&slot)?), at),
            };
            view.outline.push(crate::OutlineItem {
                title: entry
                    .title
                    .clone()
                    .or_else(|| was[i].map(|old| old.title.clone()))?,
                page,
                at,
                depth: entry.depth,
                has_children: entries
                    .get(i + 1)
                    .is_some_and(|next| next.depth > entry.depth),
            });
        }
        Some(Arc::new(view))
    }

    /// Append the detected headings in a single undo step, preserving existing destinations.
    #[tracing::instrument(skip_all, fields(pages=self.page_count()))]
    pub fn bookmarks_from_headings(&mut self) -> Result<usize> {
        let mut entries = self.bookmarks_now()?;
        let mut levels = Vec::new();
        let before = entries.len();
        for (page, level, title) in crate::accessibility::headings(self)? {
            if entries.len() >= self.limits.max_outline_items {
                return Err(Error::BudgetExceeded("too many bookmarks".into()));
            }
            while levels.last().is_some_and(|l| *l >= level) {
                levels.pop();
            }
            if levels.len() + 1 >= self.limits.max_depth {
                return Err(Error::BudgetExceeded("bookmark tree too deep".into()));
            }
            entries.push(Entry {
                origin: Origin::New {
                    slot: self.current.pages[page].slot_id,
                    at: None,
                },
                title: Some(clean(&title)?),
                depth: levels.len(),
            });
            levels.push(level);
        }
        let count = entries.len() - before;
        if count != 0 {
            self.set_bookmarks(entries);
        }
        Ok(count)
    }

    /// Give the title at `index` another name.
    pub fn rename_bookmark(&mut self, index: usize, title: &str) -> Result<()> {
        let title = clean(title)?;
        let mut entries = self.bookmarks_with(index)?;
        entries[index].title = Some(title);
        self.set_bookmarks(entries);
        Ok(())
    }

    /// Delete the title at `index` and those under it.
    pub fn delete_bookmark(&mut self, index: usize) -> Result<()> {
        let mut entries = self.bookmarks_with(index)?;
        let end = end_of(&entries, index);
        entries.drain(index..end);
        self.set_bookmarks(entries);
        Ok(())
    }

    /// Move the title at `index` with those under it. Returns where it is then, or `None` when
    /// it cannot go there.
    pub fn move_bookmark(&mut self, index: usize, to: BookmarkMove) -> Result<Option<usize>> {
        let mut entries = self.bookmarks_with(index)?;
        let end = end_of(&entries, index);
        let depth = entries[index].depth;
        // The title above it on the same level, unless it is the first there.
        let above = (0..index)
            .rev()
            .take_while(|i| entries[*i].depth >= depth)
            .find(|i| entries[*i].depth == depth);
        let new = match to {
            BookmarkMove::Up => {
                let Some(above) = above else { return Ok(None) };
                entries[above..end].rotate_left(index - above);
                above
            }
            BookmarkMove::Down => {
                if entries.get(end).is_none_or(|e| e.depth != depth) {
                    return Ok(None);
                }
                let next = end_of(&entries, end);
                entries[index..next].rotate_left(end - index);
                index + next - end
            }
            BookmarkMove::In => {
                let deepest = entries[index..end].iter().map(|e| e.depth).max();
                if above.is_none() || deepest.unwrap_or(depth) + 2 >= self.limits.max_depth {
                    return Ok(None);
                }
                for entry in &mut entries[index..end] {
                    entry.depth += 1;
                }
                index
            }
            BookmarkMove::Out => {
                if depth == 0 {
                    return Ok(None);
                }
                let parent = (0..index).rev().find(|i| entries[*i].depth < depth);
                let next = end_of(&entries, parent.unwrap_or(0));
                for entry in &mut entries[index..end] {
                    entry.depth -= 1;
                }
                entries[index..next].rotate_left(end - index);
                index + next - end
            }
        };
        self.set_bookmarks(entries);
        Ok(Some(new))
    }
}
