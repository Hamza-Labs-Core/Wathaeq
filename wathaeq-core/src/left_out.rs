// SPDX-License-Identifier: MPL-2.0
//! What a whole document says about pages that are not in it any more: the reading structure for
//! screen readers, which holds descriptions and texts of its own, and article threads.

use crate::writer::{PdfBuilder, PdfVal};
use std::collections::{HashMap, HashSet};

/// Take out of a new file what stands for pages that are not among `pages`. `partial` says that
/// pages are left out now; others may have been deleted before.
pub(crate) fn clean(
    builder: &mut PdfBuilder,
    catalog: &mut PdfVal,
    pages: &HashSet<u32>,
    partial: bool,
    max_depth: usize,
) {
    if partial {
        // They stand for the file as it was: rights and seals over all of it, where its pages
        // were copied from, what is noted about each recipient, notes of other apps, and a form
        // that is drawn from its second copy of the values.
        for key in [
            b"Perms".as_slice(),
            b"SpiderInfo",
            b"DPartRoot",
            b"PieceInfo",
            b"NeedsRendering",
        ] {
            catalog.dict_remove(key);
        }
        let names = catalog.dict_get(b"Names").cloned();
        let old = [b"IDS".as_slice(), b"URLS", b"XFAResources"];
        match names {
            Some(PdfVal::Ref(id, _)) => {
                if let Some(names) = builder.get_object_mut(id) {
                    for key in old {
                        names.dict_remove(key);
                    }
                }
            }
            Some(mut names) => {
                for key in old {
                    names.dict_remove(key);
                }
                catalog.dict_set(b"Names", names);
            }
            None => {}
        }
    }
    structure(builder, catalog, pages, max_depth);
    threads(builder, catalog, pages);
}

/// Whether the page that `key` names is there, if it names one.
fn page_of(dict: &PdfVal, key: &[u8], pages: &HashSet<u32>) -> Option<bool> {
    match dict.dict_get(key)? {
        PdfVal::Ref(id, _) => Some(pages.contains(id)),
        PdfVal::Null => Some(false),
        _ => None,
    }
}

fn is_there(builder: &PdfBuilder, val: &PdfVal) -> bool {
    match val {
        PdfVal::Null => false,
        PdfVal::Ref(id, _) => !matches!(builder.get_object(*id), None | Some(PdfVal::Null)),
        _ => true,
    }
}

/// Whether an element, or something written inside it, names a page that is gone.
fn names_lost(val: &PdfVal, pages: &HashSet<u32>, depth: usize) -> bool {
    match val {
        PdfVal::Dict(_) => {
            page_of(val, b"Pg", pages) == Some(false)
                || depth < 8
                    && val
                        .dict_get(b"K")
                        .is_some_and(|kids| names_lost(kids, pages, depth + 1))
        }
        PdfVal::Array(items) => items.iter().any(|v| names_lost(v, pages, depth + 1)),
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Stays,
    /// It stays without something that was below it.
    Cut,
    /// Nothing says where it is.
    Empty,
    Gone,
}

struct Tree<'a> {
    builder: &'a mut PdfBuilder,
    pages: &'a HashSet<u32>,
    seen: HashMap<u32, Part>,
    empty: Vec<u32>,
    max_depth: usize,
}

/// Texts that stand for all that is in an element.
fn without_texts(element: &mut PdfVal) {
    for key in [b"ActualText".as_slice(), b"Alt", b"E", b"T"] {
        element.dict_remove(key);
    }
}

impl Tree<'_> {
    /// `page` says whether the page of the elements around it is there. Also gives what is to be
    /// written instead of something that has no number of its own.
    fn part(&mut self, val: &PdfVal, page: Option<bool>, depth: usize) -> (Part, Option<PdfVal>) {
        match val {
            PdfVal::Int(_) => (
                if page == Some(false) {
                    Part::Gone
                } else {
                    Part::Stays
                },
                None,
            ),
            PdfVal::Ref(id, _) => {
                if let Some(known) = self.seen.get(id) {
                    return (*known, None);
                }
                self.seen.insert(*id, Part::Stays);
                let part = match self.builder.get_object(*id).cloned() {
                    None | Some(PdfVal::Null) => Part::Gone,
                    Some(element) => {
                        let (part, new) = self.element(&element, page, depth);
                        match (part, new) {
                            (Part::Gone, _) => self.builder.set_object(*id, PdfVal::Null),
                            (Part::Empty, _) => self.empty.push(*id),
                            (_, Some(new)) => self.builder.set_object(*id, new),
                            _ => {}
                        }
                        part
                    }
                };
                self.seen.insert(*id, part);
                (part, None)
            }
            PdfVal::Dict(_) => self.element(val, page, depth),
            _ => (Part::Gone, None),
        }
    }

    fn element(
        &mut self,
        val: &PdfVal,
        page: Option<bool>,
        depth: usize,
    ) -> (Part, Option<PdfVal>) {
        if depth > self.max_depth {
            return (Part::Stays, None);
        }
        let own = page_of(val, b"Pg", self.pages);
        let page = own.or(page);
        let by_page = if page == Some(false) {
            Part::Gone
        } else {
            Part::Stays
        };
        match val.dict_get(b"Type") {
            Some(PdfVal::Name(kind)) if kind == b"MCR" => return (by_page, None),
            Some(PdfVal::Name(kind)) if kind == b"OBJR" => {
                let there = val
                    .dict_get(b"Obj")
                    .is_some_and(|object| is_there(self.builder, object));
                return (if there { by_page } else { Part::Gone }, None);
            }
            _ => {}
        }
        let kids = match val.dict_get(b"K") {
            Some(PdfVal::Array(kids)) => kids.clone(),
            Some(PdfVal::Ref(id, _)) => match self.builder.get_object(*id) {
                Some(PdfVal::Array(kids)) => kids.clone(),
                _ => val.dict_get(b"K").cloned().into_iter().collect(),
            },
            Some(kid) => vec![kid.clone()],
            None => Vec::new(),
        };
        let (mut stays, mut cut, mut changed) = (false, false, false);
        let mut kept = Vec::with_capacity(kids.len());
        for kid in kids {
            let (part, new) = self.part(&kid, page, depth + 1);
            stays |= matches!(part, Part::Stays | Part::Cut);
            cut |= matches!(part, Part::Gone | Part::Cut);
            changed |= new.is_some();
            if part != Part::Gone {
                kept.push(new.unwrap_or(kid));
            }
        }
        if !stays {
            let gone = cut || own == Some(false);
            return (if gone { Part::Gone } else { Part::Empty }, None);
        }
        if !cut && !changed {
            return (Part::Stays, None);
        }
        let mut new = val.clone();
        new.dict_set(b"K", PdfVal::Array(kept));
        if cut {
            without_texts(&mut new);
        }
        (if cut { Part::Cut } else { Part::Stays }, Some(new))
    }
}

fn structure(
    builder: &mut PdfBuilder,
    catalog: &mut PdfVal,
    pages: &HashSet<u32>,
    max_depth: usize,
) {
    let Some(root) = catalog.dict_get(b"StructTreeRoot").cloned() else {
        return;
    };
    // Most files lost nothing, and the tree can be large.
    if !builder.objects().values().any(|v| names_lost(v, pages, 0)) {
        return;
    }
    let mut tree = Tree {
        builder: &mut *builder,
        pages,
        seen: HashMap::new(),
        empty: Vec::new(),
        max_depth,
    };
    let (part, new) = tree.part(&root, None, 0);
    let Tree { seen, empty, .. } = tree;
    if part == Part::Gone {
        catalog.dict_remove(b"StructTreeRoot");
        catalog.dict_remove(b"MarkInfo");
    } else if let Some(new) = new {
        catalog.dict_set(b"StructTreeRoot", new);
    }
    for id in empty {
        if let Some(element) = builder.get_object_mut(id) {
            without_texts(element);
        }
    }
    // Elements that only the lists beside the tree still name.
    let lost: Vec<u32> = builder
        .objects()
        .iter()
        .filter(|(id, val)| {
            !matches!(seen.get(id), Some(Part::Stays | Part::Cut))
                && val.dict_get(b"S").is_some()
                && page_of(val, b"Pg", pages) == Some(false)
        })
        .map(|(id, _)| *id)
        .collect();
    for id in lost {
        builder.set_object(id, PdfVal::Null);
    }
}

fn next(builder: &PdfBuilder, id: u32, key: &[u8]) -> Option<u32> {
    match builder.get_object(id)?.dict_get(key)? {
        PdfVal::Ref(next, _) => Some(*next),
        _ => None,
    }
}

fn threads(builder: &mut PdfBuilder, catalog: &mut PdfVal, pages: &HashSet<u32>) {
    let list = match catalog.dict_get(b"Threads") {
        Some(PdfVal::Ref(id, _)) => builder.get_object(*id),
        other => other,
    };
    let Some(PdfVal::Array(list)) = list.cloned() else {
        return;
    };
    let mut kept = Vec::with_capacity(list.len());
    let mut changed = false;
    for thread in list {
        let PdfVal::Ref(id, _) = thread else {
            kept.push(thread);
            continue;
        };
        // The places where the article goes on, in a ring.
        let mut ring = Vec::new();
        let mut seen = HashSet::new();
        let mut at = next(builder, id, b"F");
        while let Some(bead) = at.filter(|bead| seen.insert(*bead)) {
            ring.push(bead);
            at = next(builder, bead, b"N");
        }
        let (stay, lost): (Vec<u32>, Vec<u32>) = ring.into_iter().partition(|bead| {
            let bead = builder.get_object(*bead);
            bead.is_some_and(|bead| page_of(bead, b"P", pages) != Some(false))
        });
        if lost.is_empty() {
            kept.push(thread);
            continue;
        }
        changed = true;
        for bead in lost {
            builder.set_object(bead, PdfVal::Null);
        }
        for (i, bead) in stay.iter().enumerate() {
            let after = stay[(i + 1) % stay.len()];
            let before = stay[(i + stay.len() - 1) % stay.len()];
            if let Some(bead) = builder.get_object_mut(*bead) {
                bead.dict_set(b"N", PdfVal::obj_ref(after));
                bead.dict_set(b"V", PdfVal::obj_ref(before));
            }
        }
        match (stay.first(), builder.get_object_mut(id)) {
            (Some(first), Some(object)) => {
                object.dict_set(b"F", PdfVal::obj_ref(*first));
                kept.push(thread);
            }
            _ => builder.set_object(id, PdfVal::Null),
        }
    }
    if !changed {
        return;
    }
    if kept.is_empty() {
        catalog.dict_remove(b"Threads");
    } else {
        catalog.dict_set(b"Threads", PdfVal::Array(kept));
    }
}
