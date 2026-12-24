// SPDX-License-Identifier: MPL-2.0
//! Cutting a document into smaller files, one at a time, so a large file never has to be in
//! memory many times over.

use crate::document::Document;
use crate::error::{Error, Result};
use crate::pages::{extract_pages_checked, parse_page_list_ordered};
use std::ops::ControlFlow;

/// Where to cut a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SplitBy {
    /// Every so many pages.
    Pages(usize),
    /// At bookmarks: the outermost ones that make more than one part.
    Bookmarks,
    /// As few parts as fit in this many bytes each. A page that is larger stands alone.
    Size(usize),
    /// One part for each list of pages, such as `1-3` and `5, 8`.
    Lists(Vec<String>),
}

/// One file to be made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    /// The bookmark it starts at.
    pub title: Option<String>,
    /// Its pages, from zero.
    pub pages: Vec<usize>,
    /// Something on its pages could not be read to its end, so the file may hold content of
    /// other pages. Known once it is made.
    pub unclear: bool,
}

impl Part {
    fn plain(pages: impl IntoIterator<Item = usize>) -> Self {
        Self {
            title: None,
            pages: pages.into_iter().collect(),
            unclear: false,
        }
    }
}

fn whole(doc: &Document) -> Result<()> {
    if doc.has_unexposed_pages() {
        return Err(Error::BudgetExceeded(format!(
            "only {} of {} pages could be read, so the file cannot be split",
            doc.page_count(),
            doc.total_pages()
        )));
    }
    Ok(())
}

fn at_bookmarks(doc: &Document) -> Vec<Part> {
    let total = doc.page_count();
    let deepest = doc.outline().iter().map(|b| b.depth).max().unwrap_or(0);
    // Often a single bookmark with the title of the book holds all the chapters.
    for depth in 0..=deepest {
        let mut starts: Vec<(usize, usize, &str)> = doc
            .outline()
            .iter()
            .filter(|b| b.depth <= depth)
            .filter_map(|b| {
                let page = b.page.filter(|p| *p < total)?;
                Some((page, b.depth, b.title.as_str()))
            })
            .collect();
        // Where a book and its first chapter start on the same page, the chapter names it.
        starts.sort_by_key(|(page, depth, _)| (*page, std::cmp::Reverse(*depth)));
        starts.dedup_by_key(|(page, ..)| *page);
        let mut parts: Vec<(usize, Option<&str>)> = Vec::new();
        if starts.first().is_some_and(|(page, ..)| *page > 0) {
            parts.push((0, None));
        }
        parts.extend(
            starts
                .into_iter()
                .map(|(page, _, title)| (page, Some(title))),
        );
        if parts.len() > 1 {
            let ends: Vec<usize> = parts.iter().skip(1).map(|p| p.0).chain([total]).collect();
            return parts
                .into_iter()
                .zip(ends)
                .map(|((start, title), end)| Part {
                    title: title.map(str::to_string),
                    pages: (start..end).collect(),
                    unclear: false,
                })
                .collect();
        }
    }
    vec![Part::plain(0..total)]
}

/// The parts a document would be cut into. By size there is no telling before it is done.
pub fn plan_parts(doc: &Document, by: &SplitBy) -> Result<Option<Vec<Part>>> {
    whole(doc)?;
    let total = doc.page_count();
    Ok(Some(match by {
        SplitBy::Size(_) => return Ok(None),
        SplitBy::Pages(0) => {
            return Err(Error::InvalidPdf("a part needs at least one page".into()))
        }
        SplitBy::Pages(n) => (0..total)
            .step_by(*n)
            .map(|start| Part::plain(start..start.saturating_add(*n).min(total)))
            .collect(),
        SplitBy::Bookmarks => at_bookmarks(doc),
        SplitBy::Lists(lists) => {
            let mut parts = Vec::with_capacity(lists.len());
            for list in lists {
                let pages = parse_page_list_ordered(list, total)?;
                if pages.is_empty() {
                    return Err(Error::InvalidPdf(format!("no pages in '{list}'")));
                }
                parts.push(Part::plain(pages));
            }
            parts
        }
    }))
}

/// Cut `doc`, handing over each part and how much is done, from 0 to 1, as soon as it is ready.
/// Breaking off ends it with [`Error::Cancelled`]. Returns how many parts there were.
pub fn split_document(
    doc: &Document,
    by: &SplitBy,
    mut keep: impl FnMut(&Part, Vec<u8>, f32) -> ControlFlow<()>,
) -> Result<usize> {
    let mut put = |part: &Part, bytes, done| match keep(part, bytes, done) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(()) => Err(Error::Cancelled),
    };
    if let Some(parts) = plan_parts(doc, by)? {
        let count = parts.len();
        for (i, mut part) in parts.into_iter().enumerate() {
            let new = extract_pages_checked(doc, &part.pages)?;
            part.unclear = new.unclear;
            put(&part, new.bytes, (i + 1) as f32 / count as f32)?;
        }
        return Ok(count);
    }
    let SplitBy::Size(most) = *by else {
        return Ok(0);
    };
    let total = doc.page_count();
    let (mut start, mut count, mut guess) = (0, 0, 1);
    while start < total {
        let (mut end, mut new) = (start + 1, extract_pages_checked(doc, &[start])?);
        // Take more pages in growing steps, then in shrinking ones once they no longer fit.
        let (mut step, mut growing) = (guess, true);
        while step > 0 && new.bytes.len() <= most {
            let next = end.saturating_add(step).min(total);
            if next == end {
                break;
            }
            let pages: Vec<usize> = (start..next).collect();
            let more = extract_pages_checked(doc, &pages)?;
            if more.bytes.len() <= most {
                (end, new) = (next, more);
                step = if growing { step * 2 } else { step / 2 };
            } else {
                growing = false;
                step = (next - end) / 2;
            }
        }
        guess = ((end - start) / 2).max(1);
        count += 1;
        let mut part = Part::plain(start..end);
        part.unclear = new.unclear;
        put(&part, new.bytes, end as f32 / total as f32)?;
        start = end;
    }
    Ok(count)
}
