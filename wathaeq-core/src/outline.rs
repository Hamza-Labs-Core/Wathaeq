// SPDX-License-Identifier: MPL-2.0
//! Outline (bookmark) tree, embedded-files listing, and page link annotations.

use crate::document::{PageLink, Rect};
use crate::limits::Limits;
use crate::security::{decode_pdf_string, BlockedActionKind, LinkTarget};
use hayro_interpret::kurbo::Point;
use hayro_interpret::util::TransformExt;
use hayro_syntax::object::{Array, Dict, Name, Object, ObjectIdentifier, Rect as PdfRect, Stream, String as PdfString};
use hayro_syntax::page::Page;
use hayro_syntax::Pdf;
use std::collections::{HashMap, HashSet};

/// A flattened bookmark item from `/Outlines`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutlineItem {
    /// Decoded bookmark title.
    pub title: String,
    /// Zero-based destination page index, if resolved.
    pub page: Option<usize>,
    /// Nesting depth (`0` = top-level).
    pub depth: usize,
    /// Whether this entry has child bookmarks.
    pub has_children: bool,
}

/// Read-only metadata for an embedded file inside `/Names -> /EmbeddedFiles`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedFile {
    /// Display filename (`/UF` or `/F`).
    pub name: String,
    /// Optional human description (`/Desc`).
    pub description: Option<String>,
    /// Uncompressed/declared size in bytes if available.
    pub size_bytes: Option<usize>,
    /// True if filename has a potentially executable extension (UI warning cue).
    pub potentially_executable: bool,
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

/// Extract bookmarks from `/Outlines` with strict cycle detection and item/depth caps.
pub(crate) fn extract_outline(
    pdf: &Pdf,
    page_ids: &HashMap<ObjectIdentifier, usize>,
    limits: Limits,
) -> Vec<OutlineItem> {
    let xref = pdf.xref();
    let Some(catalog) = xref.get::<Dict<'_>>(xref.root_id()) else {
        return Vec::new();
    };
    let Some(outlines) = catalog.get::<Dict<'_>>(b"Outlines") else {
        return Vec::new();
    };
    let Some(first_ref) = outlines.get_ref(b"First") else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut visited = HashSet::new();
    walk_outline_siblings(
        pdf,
        first_ref.into(),
        0,
        page_ids,
        limits,
        &mut visited,
        &mut out,
    );
    out
}

fn walk_outline_siblings(
    pdf: &Pdf,
    mut current: ObjectIdentifier,
    depth: usize,
    page_ids: &HashMap<ObjectIdentifier, usize>,
    limits: Limits,
    visited: &mut HashSet<ObjectIdentifier>,
    out: &mut Vec<OutlineItem>,
) {
    if depth >= limits.max_depth {
        return;
    }
    while out.len() < limits.max_outline_items {
        if !visited.insert(current) {
            break;
        }
        let Some(dict) = pdf.xref().get::<Dict<'_>>(current) else {
            break;
        };
        let title = dict
            .get::<PdfString<'_>>(b"Title")
            .map(|s| decode_pdf_string(s.as_bytes()))
            .unwrap_or_default();
        let page = resolve_dest_page(&dict, page_ids);
        let child_ref = dict.get_ref(b"First");
        out.push(OutlineItem {
            title,
            page,
            depth,
            has_children: child_ref.is_some(),
        });

        if let Some(child) = child_ref {
            walk_outline_siblings(pdf, child.into(), depth + 1, page_ids, limits, visited, out);
        }

        match dict.get_ref(b"Next") {
            Some(next) => current = next.into(),
            None => break,
        }
    }
}

fn resolve_dest_page(dict: &Dict<'_>, page_ids: &HashMap<ObjectIdentifier, usize>) -> Option<usize> {
    if let Some(dest) = dict.get::<Array<'_>>(b"Dest") {
        return dest_array_to_page(&dest, page_ids);
    }
    if let Some(action) = dict.get::<Dict<'_>>(b"A") {
        if action
            .get::<Name<'_>>(b"S")
            .is_some_and(|n| n.as_str() == "GoTo")
        {
            if let Some(d) = action.get::<Array<'_>>(b"D") {
                return dest_array_to_page(&d, page_ids);
            }
        }
    }
    None
}

fn dest_array_to_page(
    dest: &Array<'_>,
    page_ids: &HashMap<ObjectIdentifier, usize>,
) -> Option<usize> {
    let first = dest.raw_iter().next()?;
    match first {
        hayro_syntax::object::MaybeRef::Ref(r) => page_ids.get(&r.into()).copied(),
        hayro_syntax::object::MaybeRef::NotRef(Object::Number(n)) => {
            let idx = n.as_i64();
            usize::try_from(idx).ok()
        }
        _ => None,
    }
}

/// Extract read-only embedded file listings from `/Catalog -> /Names -> /EmbeddedFiles`.
pub(crate) fn extract_embedded_files(pdf: &Pdf, limits: Limits) -> Vec<EmbeddedFile> {
    let xref = pdf.xref();
    let Some(catalog) = xref.get::<Dict<'_>>(xref.root_id()) else {
        return Vec::new();
    };
    let Some(names) = catalog.get::<Dict<'_>>(b"Names") else {
        return Vec::new();
    };
    let Some(ef_tree) = names.get::<Dict<'_>>(b"EmbeddedFiles") else {
        return Vec::new();
    };

    let mut out = Vec::new();
    walk_name_tree(&ef_tree, 0, limits, &mut out);
    out
}

fn walk_name_tree(node: &Dict<'_>, depth: usize, limits: Limits, out: &mut Vec<EmbeddedFile>) {
    if depth >= limits.max_depth || out.len() >= limits.max_embedded_files {
        return;
    }
    if let Some(names_arr) = node.get::<Array<'_>>(b"Names") {
        let mut iter = names_arr.iter::<Object<'_>>();
        while let (Some(key_obj), Some(val_obj)) = (iter.next(), iter.next()) {
            if out.len() >= limits.max_embedded_files {
                break;
            }
            let fallback_name = match key_obj {
                Object::String(s) => decode_pdf_string(s.as_bytes()),
                _ => String::new(),
            };
            if let Some(filespec) = val_obj.into_dict() {
                let name = filespec
                    .get::<PdfString<'_>>(b"UF")
                    .or_else(|| filespec.get::<PdfString<'_>>(b"F"))
                    .map(|s| decode_pdf_string(s.as_bytes()))
                    .filter(|s| !s.is_empty())
                    .unwrap_or(fallback_name);
                let description = filespec
                    .get::<PdfString<'_>>(b"Desc")
                    .map(|s| decode_pdf_string(s.as_bytes()));
                let size_bytes = filespec
                    .get::<Dict<'_>>(b"EF")
                    .and_then(|ef| {
                        ef.get::<Stream<'_>>(b"UF")
                            .or_else(|| ef.get::<Stream<'_>>(b"F"))
                    })
                    .and_then(|s| s.dict().get::<i64>(b"Length"))
                    .and_then(|n| usize::try_from(n).ok());
                let potentially_executable = is_dangerous_extension(&name);
                out.push(EmbeddedFile {
                    name,
                    description,
                    size_bytes,
                    potentially_executable,
                });
            }
        }
    }
    if let Some(kids) = node.get::<Array<'_>>(b"Kids") {
        for kid in kids.filter_iter::<Dict<'_>>() {
            walk_name_tree(&kid, depth + 1, limits, out);
        }
    }
}

fn is_dangerous_extension(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    [
        ".exe", ".bat", ".cmd", ".com", ".msi", ".ps1", ".vbs", ".js", ".jse", ".wsf", ".scr",
        ".hta", ".lnk", ".jar", ".app", ".dmg", ".pkg", ".sh", ".dll",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

/// Extract clickable `/Link` annotations for one page in rendered top-left page coordinates.
pub(crate) fn extract_page_links(
    page: &Page<'_>,
    page_ids: &HashMap<ObjectIdentifier, usize>,
    page_count: usize,
    limits: Limits,
) -> Vec<PageLink> {
    let Some(annots) = page.raw().get::<Array<'_>>(b"Annots") else {
        return Vec::new();
    };
    let transform = page.initial_transform(true).to_kurbo();
    let mut links = Vec::new();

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

        let target = if let Some(dest_page) = resolve_dest_page(&annot, page_ids) {
            if dest_page < page_count {
                LinkTarget::InternalPage(dest_page)
            } else {
                continue;
            }
        } else if let Some(action) = annot.get::<Dict<'_>>(b"A") {
            match action.get::<Name<'_>>(b"S").as_deref() {
                Some(b"URI") => {
                    let Some(uri) = action.get::<PdfString<'_>>(b"URI") else {
                        continue;
                    };
                    LinkTarget::ExternalUri(decode_pdf_string(uri.as_bytes()))
                }
                Some(b"JavaScript") => LinkTarget::Blocked(BlockedActionKind::JavaScript),
                Some(b"Launch") => LinkTarget::Blocked(BlockedActionKind::Launch),
                Some(b"SubmitForm") => LinkTarget::Blocked(BlockedActionKind::SubmitForm),
                Some(b"ImportData") => LinkTarget::Blocked(BlockedActionKind::ImportData),
                Some(b"GoToR") => LinkTarget::Blocked(BlockedActionKind::GoToRemote),
                Some(b"GoToE") => LinkTarget::Blocked(BlockedActionKind::GoToEmbedded),
                _ => continue,
            }
        } else {
            continue;
        };

        links.push(PageLink { rect, target });
    }

    links
}
