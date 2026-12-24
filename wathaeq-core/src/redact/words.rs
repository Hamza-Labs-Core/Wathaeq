// SPDX-License-Identifier: MPL-2.0
//! Words for reading aloud and copying, which a file keeps beside a drawing. They can be written
//! in the stream or in a list that several pages share.

use super::content::{lists_of, parse, Op};
use super::drawn::all_on;
use super::needed::{drawing, shown_content};
use super::{Outcome, RedactError};
use crate::document::Document;
use crate::security::decode_pdf_string;
use crate::writer::PdfVal;
use crate::Error;
use hayro_syntax::object::{Dict, MaybeRef, Name, Object, Stream, String as PdfString};
use hayro_syntax::page::Resources;
use std::collections::BTreeSet;

type Words = BTreeSet<String>;

const KEYS: [&[u8]; 3] = [b"ActualText", b"Alt", b"E"];

fn add(bytes: &[u8], out: &mut Words) {
    let word = decode_pdf_string(bytes);
    if !word.trim().is_empty() {
        out.insert(word);
    }
}

/// What a dictionary says, and those written in it.
fn of_dict(dict: &Dict<'_>, depth: usize, out: &mut Words) {
    for key in KEYS {
        if let Some(word) = dict.get::<PdfString<'_>>(key) {
            add(word.as_bytes(), out);
        }
    }
    for (_, val) in dict.entries() {
        if let MaybeRef::NotRef(val) = val {
            of_object(&val, depth + 1, out);
        }
    }
}

fn of_object(object: &Object<'_>, depth: usize, out: &mut Words) {
    if depth > 32 {
        return;
    }
    match object {
        Object::Dict(d) => of_dict(d, depth, out),
        Object::Stream(s) => of_dict(s.dict(), depth, out),
        Object::Array(items) => {
            for item in items.raw_iter() {
                if let MaybeRef::NotRef(item) = item {
                    of_object(&item, depth + 1, out);
                }
            }
        }
        _ => {}
    }
}

fn of_val(val: &PdfVal, out: &mut Words) {
    match val {
        PdfVal::Dict(entries) => {
            for (key, val) in entries {
                match val {
                    PdfVal::Str(word) if KEYS.contains(&key.as_slice()) => add(word, out),
                    val => of_val(val, out),
                }
            }
        }
        PdfVal::Array(items) => items.iter().for_each(|v| of_val(v, out)),
        _ => {}
    }
}

/// What a mark in a stream says, itself or through a list.
pub(super) fn of_mark(op: &Op, lists: &[&Resources<'_>]) -> Words {
    let mut out = Words::new();
    if !matches!(op.name.as_slice(), b"BDC" | b"DP") {
        return out;
    }
    match op.args.get(1) {
        Some(PdfVal::Name(name)) => {
            for res in lists {
                if let Some(dict) = res.properties.get::<Dict<'_>>(name) {
                    of_dict(&dict, 0, &mut out);
                }
            }
        }
        Some(val) => of_val(val, &mut out),
        None => {}
    }
    out
}

/// A mark that says nothing any more, unless it is a layer. What it said is added to `gone`.
pub(super) fn silence(op: &mut Op, lists: &[&Resources<'_>], gone: &mut Words) {
    if op.name == b"BDC" && !op.is_layer() {
        gone.extend(of_mark(op, lists));
        op.name = b"BMC".to_vec();
        op.args.truncate(1);
    }
}

/// What the marks of a stream say, and which of that belongs to something that is drawn. `scan`:
/// letters that are only there to be searched count as drawn.
fn said(ops: &[Op], lists: &[&Resources<'_>], scan: bool) -> (Words, Words) {
    let (mut all, mut used) = (Words::new(), Words::new());
    let mut open: Vec<(Words, bool)> = Vec::new();
    let mut unseen = false;
    let mut saved = Vec::new();
    for op in ops {
        match op.name.as_slice() {
            b"q" => saved.push(unseen),
            b"Q" => unseen = saved.pop().unwrap_or(unseen),
            b"Tr" => unseen = matches!(op.number(0) as i32, 3 | 7),
            _ if op.shows_text() && (unseen && !scan || op.has_no_letters()) => {}
            b"BMC" | b"BDC" | b"DP" => {
                let words = of_mark(op, lists);
                all.extend(words.iter().cloned());
                if op.name != b"DP" {
                    open.push((words, false));
                }
            }
            b"EMC" => {
                if let Some((words, true)) = open.pop() {
                    used.extend(words);
                }
            }
            _ if op.draws() => open.iter_mut().for_each(|o| o.1 = true),
            _ => {}
        }
    }
    (all, used)
}

/// Everything that the marks on a page say, for one that becomes a picture.
pub(super) fn on_page(doc: &Document, page: usize, drawings: &BTreeSet<u32>) -> Words {
    let mut out = Words::new();
    let limits = doc.limits();
    let pages = doc.raw_pdf().pages();
    let Some(raw) = pages.get(page) else {
        return out;
    };
    let lists = [raw.resources()];
    for name in raw.resources().properties.keys() {
        if let Some(dict) = raw.resources().properties.get::<Dict<'_>>(&name) {
            of_dict(&dict, 0, &mut out);
        }
    }
    if let Ok(ops) = shown_content(raw, limits).and_then(|data| parse(&data, limits)) {
        out.extend(said(&ops, &lists, false).0);
    }
    for object in doc.raw_pdf().objects() {
        let Object::Stream(s) = object else { continue };
        if !drawings.contains(&s.obj_id().obj_number) || !is_drawing(&s) {
            continue;
        }
        let own = s.dict().get::<Dict<'_>>(b"Resources").map(Resources::new);
        let lists = [own.as_ref().unwrap_or(raw.resources())];
        let ops = drawing(&s, limits).and_then(|data| parse(&data, limits));
        out.extend(
            ops.map(|ops| said(&ops, &lists, false).0)
                .unwrap_or_default(),
        );
    }
    out
}

fn is_drawing(s: &Stream<'_>) -> bool {
    let kind = s.dict().get::<Name<'_>>(b"Subtype");
    kind.as_deref() == Some(b"Form".as_slice()) || s.dict().contains_key(b"BBox")
}

/// None of the removed words may be in the new file, unless something that is still drawn says
/// the same. On the `marked` pages, letters that are only there to be searched do not count.
pub(super) fn check(new: &Document, gone: &Words, marked: &BTreeSet<usize>) -> Outcome<()> {
    if gone.is_empty() {
        return Ok(());
    }
    let limits = new.limits();
    let mut on_marked = BTreeSet::new();
    for &page in marked {
        on_marked.extend(all_on(new, page)?);
    }
    let mut used = Words::new();
    let mut left = Words::new();
    let mut by_page: Vec<(usize, Words)> = Vec::new();
    for (i, raw) in new.raw_pdf().pages().iter().enumerate() {
        let ops = shown_content(raw, limits).and_then(|data| parse(&data, limits));
        let (all, here) = match ops {
            Ok(ops) => said(&ops, &[raw.resources()], !marked.contains(&i)),
            // Nobody knows what it says.
            Err(_) => (gone.clone(), Words::new()),
        };
        used.extend(here);
        by_page.push((i, all));
    }
    let own = lists_of(new);
    let lists: Vec<&Resources<'_>> = own
        .iter()
        .chain(new.raw_pdf().pages().iter().map(|p| p.resources()))
        .collect();
    for object in new.raw_pdf().objects() {
        of_object(&object, 0, &mut left);
        let Object::Stream(s) = object else { continue };
        if !is_drawing(&s) {
            continue;
        }
        let ops = match drawing(&s, limits).and_then(|data| parse(&data, limits)) {
            Ok(ops) => ops,
            Err(Error::BudgetExceeded(_)) => {
                // It may say any of them, and nobody looked.
                left.extend(gone.iter().cloned());
                continue;
            }
            Err(_) => continue,
        };
        let own = s.dict().get::<Dict<'_>>(b"Resources").map(Resources::new);
        let one = own.as_ref().map(|own| [own]);
        let lists = one.as_ref().map_or(&lists[..], |own| &own[..]);
        let scan = !on_marked.contains(&s.obj_id().obj_number);
        let (all, here) = said(&ops, lists, scan);
        used.extend(here);
        left.extend(all);
    }
    let stays = |words: &Words| words.iter().any(|w| gone.contains(w) && !used.contains(w));
    let pages: Vec<usize> = by_page
        .iter()
        .filter(|(_, words)| stays(words))
        .map(|(i, _)| *i)
        .collect();
    if !pages.is_empty() {
        return Err(RedactError::Unreadable(pages));
    }
    if stays(&left) {
        return Err(RedactError::Unsure(marked.first().copied().unwrap_or(0)));
    }
    Ok(())
}
