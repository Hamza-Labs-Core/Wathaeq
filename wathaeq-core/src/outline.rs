// SPDX-License-Identifier: MPL-2.0
//! Outline (bookmark) tree, named destinations, embedded-files listing, and page link annotations.

use crate::attached::{named, stream_of, Named, Risk};
use crate::document::{PageLink, Rect};
use crate::limits::Limits;
use crate::security::{decode_pdf_string_bounded, BlockedActionKind, LinkTarget};
use hayro_interpret::kurbo::Point;
use hayro_interpret::util::TransformExt;
use hayro_syntax::object::{
    Array, Dict, MaybeRef, Name, Object, ObjectIdentifier, Rect as PdfRect, String as PdfString,
};
use hayro_syntax::page::Page;
use hayro_syntax::xref::XRef;
use hayro_syntax::Pdf;
use std::collections::{HashMap, HashSet};
use std::fmt;

/// A flattened bookmark item from `/Outlines`.
#[derive(Clone, PartialEq)]
pub struct OutlineItem {
    /// Decoded bookmark title.
    pub title: String,
    /// Zero-based destination page index, if resolved and in bounds.
    pub page: Option<usize>,
    /// Nesting depth (`0` = top-level).
    pub depth: usize,
    /// Whether this entry has child bookmarks.
    pub has_children: bool,
    /// The place on the page, in the page's own units, if the title names one.
    pub at: Option<(f32, f32)>,
}

impl fmt::Debug for OutlineItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutlineItem")
            .field("title_len", &self.title.len())
            .field("page", &self.page)
            .field("depth", &self.depth)
            .field("has_children", &self.has_children)
            .finish()
    }
}

/// Read-only metadata for an embedded file in the name tree or a page comment.
#[derive(Clone, PartialEq, Eq)]
pub struct EmbeddedFile {
    /// The name it can be saved under (`/UF` or `/F`): no folders, and nothing hides its ending.
    pub name: String,
    /// Zero-based page for a file attachment annotation.
    pub page: Option<usize>,
    /// Comment text (`/Contents`) or file description (`/Desc`).
    pub description: Option<String>,
    /// Uncompressed/declared size in bytes if available (`/Params /Size`, else `/Length`).
    pub size_bytes: Option<usize>,
    /// The name is one of a file that can run something, or misleads about what it is.
    pub potentially_executable: bool,
    /// What the ending of the name says it can do.
    pub risk: Option<Risk>,
    /// The name looks like that of another kind of file.
    pub misleading: bool,
    /// Where its bytes are. `None` when they are not in this PDF.
    pub(crate) stream: Option<ObjectIdentifier>,
    pub(crate) tree_key: Option<Vec<u8>>,
}

impl EmbeddedFile {
    /// The bytes of the file are in this PDF.
    pub fn is_here(&self) -> bool {
        self.stream.is_some()
    }
}

impl fmt::Debug for EmbeddedFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmbeddedFile")
            .field("name_len", &self.name.len())
            .field("page", &self.page)
            .field("size_bytes", &self.size_bytes)
            .field("potentially_executable", &self.potentially_executable)
            .finish()
    }
}

/// Build a map from page dictionary `ObjectIdentifier` -> zero-based page index.
pub(crate) fn page_id_map(pdf: &Pdf, max_pages: usize) -> HashMap<ObjectIdentifier, usize> {
    let mut map = HashMap::new();
    for (idx, page) in pdf.pages().iter().take(max_pages).enumerate() {
        if let Some(id) = page.raw().obj_id() {
            map.insert(id, idx);
        }
    }
    map
}

/// Build a bounded lookup map of named destinations from catalog `/Dests` (Name keys,
/// `is_name = true`) and `/Names -> /Dests` (String keys, `is_name = false`).
/// Keeping the two registries separate per ISO 32000-1 §12.3.2.3 prevents a name-tree
/// entry `(foo)` from overwriting a legacy `/Dests /foo` entry with the same spelling.
/// Returns `(map, truncated)`.
pub(crate) fn extract_named_dests(
    pdf: &Pdf,
    page_ids: &HashMap<ObjectIdentifier, usize>,
    page_count: usize,
    limits: Limits,
) -> (HashMap<(bool, Vec<u8>), usize>, bool) {
    let xref = pdf.xref();
    let Some(catalog) = xref.get::<Dict<'_>>(xref.root_id()) else {
        return (HashMap::new(), false);
    };
    let mut map = HashMap::new();
    let mut truncated = false;
    let cap = limits.max_outline_items.max(4_096);

    // Legacy PDF 1.1 catalog `/Dests` dictionary (Name keys).
    if let Some(dests_dict) = catalog.get::<Dict<'_>>(b"Dests") {
        for (k, _) in dests_dict.entries() {
            if map.len() >= cap {
                truncated = true;
                break;
            }
            if k.as_ref().len() > limits.max_string_bytes {
                truncated = true;
                continue;
            }
            if let Some(page) = resolve_named_dest_value(&dests_dict, k.as_ref(), page_ids, page_count) {
                map.insert((true, k.as_ref().to_vec()), page);
            }
        }
    }

    // PDF 1.2+ `/Names -> /Dests` name tree.
    if let Some(names) = catalog.get::<Dict<'_>>(b"Names") {
        if let Some(dests_tree) = names.get::<Dict<'_>>(b"Dests") {
            let mut visited = HashSet::new();
            let mut nodes = 0usize;
            if let Some(id) = dests_tree.obj_id() {
                visited.insert(id);
            }
            walk_dest_name_tree(
                xref,
                &dests_tree,
                page_ids,
                page_count,
                0,
                limits,
                cap,
                &mut visited,
                &mut nodes,
                &mut truncated,
                &mut map,
            );
        }
    }

    (map, truncated)
}

fn resolve_named_dest_value(
    dict: &Dict<'_>,
    key: &[u8],
    page_ids: &HashMap<ObjectIdentifier, usize>,
    page_count: usize,
) -> Option<usize> {
    if let Some(arr) = dict.get::<Array<'_>>(key) {
        return dest_array_to_page(&arr, page_ids, page_count);
    }
    if let Some(sub) = dict.get::<Dict<'_>>(key) {
        if let Some(arr) = sub.get::<Array<'_>>(b"D") {
            return dest_array_to_page(&arr, page_ids, page_count);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn walk_dest_name_tree(
    xref: &XRef,
    node: &Dict<'_>,
    page_ids: &HashMap<ObjectIdentifier, usize>,
    page_count: usize,
    depth: usize,
    limits: Limits,
    cap: usize,
    visited: &mut HashSet<ObjectIdentifier>,
    nodes: &mut usize,
    truncated: &mut bool,
    out: &mut HashMap<(bool, Vec<u8>), usize>,
) {
    if depth >= limits.max_depth || *nodes >= limits.max_objects {
        *truncated = true;
        return;
    }
    if out.len() >= cap {
        *truncated = true;
        return;
    }
    *nodes += 1;

    if let Some(names_arr) = node.get::<Array<'_>>(b"Names") {
        let mut iter = names_arr.iter::<Object<'_>>();
        while let (Some(key_obj), Some(val_obj)) = (iter.next(), iter.next()) {
            if out.len() >= cap {
                *truncated = true;
                break;
            }
            let key = match key_obj {
                Object::String(s) => {
                    let raw = s.as_bytes();
                    if raw.len() > limits.max_string_bytes {
                        *truncated = true;
                        continue;
                    }
                    raw.to_vec()
                }
                Object::Name(n) => {
                    let raw = n.as_ref();
                    if raw.len() > limits.max_string_bytes {
                        *truncated = true;
                        continue;
                    }
                    raw.to_vec()
                }
                _ => continue,
            };
            let page = match val_obj {
                Object::Array(arr) => dest_array_to_page(&arr, page_ids, page_count),
                Object::Dict(d) => d
                    .get::<Array<'_>>(b"D")
                    .and_then(|arr| dest_array_to_page(&arr, page_ids, page_count)),
                _ => None,
            };
            if let Some(p) = page {
                out.insert((false, key), p);
            }
        }
    }

    if let Some(kids) = node.get::<Array<'_>>(b"Kids") {
        for item in kids.raw_iter() {
            if out.len() >= cap || *nodes >= limits.max_objects {
                *truncated = true;
                break;
            }
            let kid = match item {
                MaybeRef::Ref(r) => {
                    let id: ObjectIdentifier = r.into();
                    if !visited.insert(id) {
                        continue;
                    }
                    let Some(d) = xref.get::<Dict<'_>>(id) else {
                        continue;
                    };
                    d
                }
                MaybeRef::NotRef(Object::Dict(d)) => d,
                _ => continue,
            };
            walk_dest_name_tree(
                xref,
                &kid,
                page_ids,
                page_count,
                depth + 1,
                limits,
                cap,
                visited,
                nodes,
                truncated,
                out,
            );
        }
    }
}

/// Extract bookmarks from `/Outlines` with strict cycle detection and item/depth caps.
/// Returns `(items, truncated)`.
pub(crate) fn extract_outline(
    pdf: &Pdf,
    page_ids: &HashMap<ObjectIdentifier, usize>,
    named_dests: &HashMap<(bool, Vec<u8>), usize>,
    page_count: usize,
    limits: Limits,
) -> (Vec<OutlineItem>, bool) {
    let xref = pdf.xref();
    let Some(catalog) = xref.get::<Dict<'_>>(xref.root_id()) else {
        return (Vec::new(), false);
    };
    let Some(outlines) = catalog.get::<Dict<'_>>(b"Outlines") else {
        return (Vec::new(), false);
    };
    let Some(first_ref) = outlines.get_ref(b"First") else {
        return (Vec::new(), false);
    };

    let mut out = Vec::new();
    let mut visited = HashSet::new();
    let mut truncated = false;
    walk_outline_siblings(
        pdf,
        first_ref.into(),
        0,
        page_ids,
        named_dests,
        page_count,
        limits,
        &mut visited,
        &mut truncated,
        &mut out,
    );
    (out, truncated)
}

#[allow(clippy::too_many_arguments)]
fn walk_outline_siblings(
    pdf: &Pdf,
    mut current: ObjectIdentifier,
    depth: usize,
    page_ids: &HashMap<ObjectIdentifier, usize>,
    named_dests: &HashMap<(bool, Vec<u8>), usize>,
    page_count: usize,
    limits: Limits,
    visited: &mut HashSet<ObjectIdentifier>,
    truncated: &mut bool,
    out: &mut Vec<OutlineItem>,
) {
    if depth >= limits.max_depth {
        *truncated = true;
        return;
    }
    loop {
        if out.len() >= limits.max_outline_items {
            *truncated = true;
            break;
        }
        if !visited.insert(current) {
            break;
        }
        let Some(dict) = pdf.xref().get::<Dict<'_>>(current) else {
            break;
        };
        let title = dict
            .get::<PdfString<'_>>(b"Title")
            .map(|s| decode_pdf_string_bounded(s.as_bytes(), limits.max_string_bytes))
            .unwrap_or_default();
        let page = resolve_dest_page(&dict, page_ids, named_dests, page_count, limits.max_string_bytes);
        let child_ref = dict.get_ref(b"First");
        out.push(OutlineItem {
            title,
            page,
            depth,
            has_children: child_ref.is_some(),
            at: place_of(&dict),
        });

        if let Some(child) = child_ref {
            walk_outline_siblings(
                pdf,
                child.into(),
                depth + 1,
                page_ids,
                named_dests,
                page_count,
                limits,
                visited,
                truncated,
                out,
            );
        }

        match dict.get_ref(b"Next") {
            Some(next) => current = next.into(),
            None => break,
        }
    }
}

/// Left and top of an explicit `/XYZ` or `/FitH` destination. A missing left edge counts as 0.
fn place_of(dict: &Dict<'_>) -> Option<(f32, f32)> {
    let dest = dict.get::<Array<'_>>(b"Dest").or_else(|| {
        let action = dict.get::<Dict<'_>>(b"A")?;
        action.get::<Array<'_>>(b"D")
    })?;
    let parts: Vec<Object<'_>> = dest.iter::<Object<'_>>().take(4).collect();
    let number = |i: usize| match parts.get(i) {
        Some(Object::Number(n)) => Some(n.as_f64() as f32).filter(|n| n.is_finite()),
        _ => None,
    };
    match parts.get(1) {
        Some(Object::Name(n)) if n.as_ref() == b"XYZ" => {
            Some((number(2).unwrap_or(0.0), number(3)?))
        }
        Some(Object::Name(n)) if n.as_ref() == b"FitH" => Some((0.0, number(2)?)),
        _ => None,
    }
}

fn resolve_dest_page(
    dict: &Dict<'_>,
    page_ids: &HashMap<ObjectIdentifier, usize>,
    named_dests: &HashMap<(bool, Vec<u8>), usize>,
    page_count: usize,
    max_string_bytes: usize,
) -> Option<usize> {
    if let Some(p) = resolve_dest_entry(dict, b"Dest", page_ids, named_dests, page_count, max_string_bytes) {
        return Some(p);
    }
    if let Some(action) = dict.get::<Dict<'_>>(b"A") {
        if action
            .get::<Name<'_>>(b"S")
            .is_some_and(|n| n.as_str() == "GoTo")
        {
            return resolve_dest_entry(&action, b"D", page_ids, named_dests, page_count, max_string_bytes);
        }
    }
    None
}

fn resolve_dest_entry(
    dict: &Dict<'_>,
    key: &[u8],
    page_ids: &HashMap<ObjectIdentifier, usize>,
    named_dests: &HashMap<(bool, Vec<u8>), usize>,
    page_count: usize,
    max_string_bytes: usize,
) -> Option<usize> {
    if let Some(arr) = dict.get::<Array<'_>>(key) {
        return dest_array_to_page(&arr, page_ids, page_count);
    }
    if let Some(s) = dict.get::<PdfString<'_>>(key) {
        if s.as_bytes().len() <= max_string_bytes {
            return named_dests
                .get(&(false, s.as_bytes().to_vec()))
                .copied()
                .filter(|&p| p < page_count);
        }
        return None;
    }
    if let Some(n) = dict.get::<Name<'_>>(key) {
        if n.as_ref().len() <= max_string_bytes {
            return named_dests
                .get(&(true, n.as_ref().to_vec()))
                .copied()
                .filter(|&p| p < page_count);
        }
        return None;
    }
    None
}

fn dest_array_to_page(
    dest: &Array<'_>,
    page_ids: &HashMap<ObjectIdentifier, usize>,
    page_count: usize,
) -> Option<usize> {
    let first = dest.raw_iter().next()?;
    let page = match first {
        MaybeRef::Ref(r) => page_ids.get(&r.into()).copied()?,
        MaybeRef::NotRef(Object::Number(n)) => usize::try_from(n.as_i64()).ok()?,
        _ => return None,
    };
    (page < page_count).then_some(page)
}

/// Preserve name-tree indices, then append comments in page order.
pub(crate) fn extract_embedded_files(pdf: &Pdf, limits: Limits) -> (Vec<EmbeddedFile>, bool) {
    let (mut out, mut truncated) = named_files(pdf, limits);
    let mut remaining = limits.max_objects;
    for (index, page) in pdf.pages().iter().take(limits.max_pages).enumerate() {
        let Some(annots) = page.raw().get::<Array<'_>>(b"Annots") else {
            continue;
        };
        for (i, object) in annots.iter::<Object<'_>>().enumerate() {
            if remaining == 0 {
                return (out, true);
            }
            if i >= limits.max_page_annotations {
                truncated = true;
                break;
            }
            remaining -= 1;
            let Some(annot) = object.into_dict() else {
                continue;
            };
            if !annot
                .get::<Name<'_>>(b"Subtype")
                .is_some_and(|n| n.as_str() == "FileAttachment")
            {
                continue;
            }
            let Some(spec) = annot.get::<Dict<'_>>(b"FS") else {
                continue;
            };
            if out.len() >= limits.max_embedded_files {
                return (out, true);
            }
            let mut file = embedded_file(&spec, String::new(), limits);
            file.page = Some(index);
            if let Some(text) = file_text(&annot, b"Contents", limits) {
                file.description = Some(text);
            }
            out.push(file);
        }
    }
    (out, truncated)
}

fn named_files(pdf: &Pdf, limits: Limits) -> (Vec<EmbeddedFile>, bool) {
    let xref = pdf.xref();
    let Some(catalog) = xref.get::<Dict<'_>>(xref.root_id()) else {
        return (Vec::new(), false);
    };
    let Some(names) = catalog.get::<Dict<'_>>(b"Names") else {
        return (Vec::new(), false);
    };
    let Some(ef_tree) = names.get::<Dict<'_>>(b"EmbeddedFiles") else {
        return (Vec::new(), false);
    };

    let mut out = Vec::new();
    let mut visited = HashSet::new();
    let mut nodes = 0usize;
    let mut truncated = false;
    if let Some(id) = ef_tree.obj_id() {
        visited.insert(id);
    }
    walk_name_tree(
        xref,
        &ef_tree,
        0,
        limits,
        &mut visited,
        &mut nodes,
        &mut truncated,
        &mut out,
    );
    (out, truncated)
}

fn file_text(dict: &Dict<'_>, key: &[u8], limits: Limits) -> Option<String> {
    dict.get::<PdfString<'_>>(key)
        .map(|s| decode_pdf_string_bounded(s.as_bytes(), limits.max_string_bytes))
        .filter(|s| !s.trim().is_empty())
}

fn embedded_file(filespec: &Dict<'_>, fallback: String, limits: Limits) -> EmbeddedFile {
    let raw_name = file_text(filespec, b"UF", limits)
        .or_else(|| file_text(filespec, b"F", limits))
        .unwrap_or(fallback);
    let Named {
        name,
        risk,
        misleading,
    } = named(&raw_name);
    let stream = stream_of(filespec);
    let description = file_text(filespec, b"Desc", limits);
    let size_bytes = stream
        .as_ref()
        .and_then(|s| {
            s.dict()
                .get::<Dict<'_>>(b"Params")
                .and_then(|p| p.get::<i64>(b"Size"))
                .or_else(|| s.dict().get::<i64>(b"Length"))
        })
        .and_then(|n| usize::try_from(n).ok());
    EmbeddedFile {
        page: None,
        name,
        description,
        size_bytes,
        potentially_executable: risk.is_some() || misleading,
        risk,
        misleading,
        stream: stream.map(|s| s.obj_id()),
        tree_key: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_name_tree(
    xref: &XRef,
    node: &Dict<'_>,
    depth: usize,
    limits: Limits,
    visited: &mut HashSet<ObjectIdentifier>,
    nodes: &mut usize,
    truncated: &mut bool,
    out: &mut Vec<EmbeddedFile>,
) {
    if depth >= limits.max_depth || *nodes >= limits.max_objects {
        *truncated = true;
        return;
    }
    if out.len() >= limits.max_embedded_files {
        *truncated = true;
        return;
    }
    *nodes += 1;

    if let Some(names_arr) = node.get::<Array<'_>>(b"Names") {
        let mut iter = names_arr.iter::<Object<'_>>();
        while let (Some(key_obj), Some(val_obj)) = (iter.next(), iter.next()) {
            if out.len() >= limits.max_embedded_files {
                *truncated = true;
                break;
            }
            let fallback_name = match &key_obj {
                Object::String(s) => {
                    decode_pdf_string_bounded(s.as_bytes(), limits.max_string_bytes)
                }
                _ => String::new(),
            };
            if let Some(filespec) = val_obj.into_dict() {
                let mut file = embedded_file(&filespec, fallback_name, limits);
                if let Object::String(key) = key_obj {
                    if key.as_bytes().len() <= limits.max_string_bytes {
                        file.tree_key = Some(key.as_bytes().to_vec());
                    }
                }
                out.push(file);
            }
        }
    }

    if let Some(kids) = node.get::<Array<'_>>(b"Kids") {
        for item in kids.raw_iter() {
            if out.len() >= limits.max_embedded_files || *nodes >= limits.max_objects {
                *truncated = true;
                break;
            }
            let kid = match item {
                MaybeRef::Ref(r) => {
                    let id: ObjectIdentifier = r.into();
                    if !visited.insert(id) {
                        continue;
                    }
                    let Some(d) = xref.get::<Dict<'_>>(id) else {
                        continue;
                    };
                    d
                }
                MaybeRef::NotRef(Object::Dict(d)) => d,
                _ => continue,
            };
            walk_name_tree(
                xref,
                &kid,
                depth + 1,
                limits,
                visited,
                nodes,
                truncated,
                out,
            );
        }
    }
}

/// Extract clickable `/Link` annotations for one page in rendered top-left page coordinates.
pub(crate) fn extract_page_links(
    page: &Page<'_>,
    page_ids: &HashMap<ObjectIdentifier, usize>,
    named_dests: &HashMap<(bool, Vec<u8>), usize>,
    page_count: usize,
    limits: Limits,
) -> Vec<PageLink> {
    let Some(annots) = page.raw().get::<Array<'_>>(b"Annots") else {
        return Vec::new();
    };
    let transform = page.initial_transform(true).to_kurbo();
    let mut links = Vec::new();
    let mut count = 0;

    for annot in annots
        .filter_iter::<Dict<'_>>()
        .take(limits.max_page_annotations)
    {
        if !annot
            .get::<Name<'_>>(b"Subtype")
            .is_some_and(|n| n.as_str() == "Link")
        {
            continue;
        }
        let ordinal = count;
        count += 1;
        let Some(pdf_rect) = annot.get::<PdfRect>(b"Rect") else {
            continue;
        };
        let p0 = transform * Point::new(pdf_rect.x0, pdf_rect.y0);
        let p1 = transform * Point::new(pdf_rect.x1, pdf_rect.y1);
        let min_x = p0.x.min(p1.x) as f32;
        let min_y = p0.y.min(p1.y) as f32;
        let max_x = p0.x.max(p1.x) as f32;
        let max_y = p0.y.max(p1.y) as f32;
        let rect = Rect {
            x: min_x,
            y: min_y,
            w: (max_x - min_x).max(1.0),
            h: (max_y - min_y).max(1.0),
        };

        let target = if let Some(dest_page) = resolve_dest_page(
            &annot,
            page_ids,
            named_dests,
            page_count,
            limits.max_string_bytes,
        ) {
            LinkTarget::InternalPage(dest_page)
        } else if let Some(action) = annot.get::<Dict<'_>>(b"A") {
            match action.get::<Name<'_>>(b"S").as_deref() {
                Some(b"URI") => {
                    let Some(uri) = action.get::<PdfString<'_>>(b"URI") else {
                        continue;
                    };
                    LinkTarget::ExternalUri(decode_pdf_string_bounded(
                        uri.as_bytes(),
                        limits.max_string_bytes,
                    ))
                }
                Some(b"JavaScript") => LinkTarget::Blocked(BlockedActionKind::JavaScript),
                Some(b"Launch") => LinkTarget::Blocked(BlockedActionKind::Launch),
                Some(b"SubmitForm") => LinkTarget::Blocked(BlockedActionKind::SubmitForm),
                Some(b"ResetForm") => LinkTarget::Blocked(BlockedActionKind::ResetForm),
                Some(b"ImportData") => LinkTarget::Blocked(BlockedActionKind::ImportData),
                Some(b"GoToR") => LinkTarget::Blocked(BlockedActionKind::GoToRemote),
                Some(b"GoToE") => LinkTarget::Blocked(BlockedActionKind::GoToEmbedded),
                Some(b"GoTo3DView") => LinkTarget::Blocked(BlockedActionKind::GoTo3DView),
                _ => continue,
            }
        } else {
            continue;
        };

        links.push(PageLink {
            rect,
            target,
            ordinal,
        });
    }

    links
}
