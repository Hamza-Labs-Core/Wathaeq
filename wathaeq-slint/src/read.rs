// SPDX-License-Identifier: MPL-2.0
//! The text of the pages in view, line by line, for screen readers.
//!
//! Slint asks for the name of an element only on behalf of a screen reader or a similar tool. So
//! the name of a page is what asks for its text: without such a tool nothing is read, and with one
//! only the pages in view are, away from the window's thread.

use super::{page_rect_to_view, ReadAloud, ReadLine, Session, ViewerWindow};
use slint::{ComponentHandle, VecModel};
use std::cell::{Cell, OnceCell, RefCell};
use std::ops::Range;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, TryRecvError};
use std::sync::Arc;
use wathaeq_core::{text::SourcePaint, Document, PageText, Rect};

/// Elements for one page. A page with more lines gets several lines in each element.
const MOST_ELEMENTS: usize = 400;
/// Pages waiting to be read. More than fit in a window; older ones were scrolled past.
const MOST_WAITING: usize = 64;

type Wanted = (Arc<Document>, usize);

/// The text of a page if it was read before. Never reads it now.
fn known(doc: &Document, page: usize) -> Option<&PageText> {
    doc.page_text_cancellable(page, &AtomicBool::new(true)).ok()
}

/// The parts of a page's text to read one after another, with their places on the page.
fn parts(text: &PageText, most: usize) -> Vec<(String, Rect)> {
    let mut lines: Vec<Range<usize>> = Vec::new();
    let mut start = 0;
    for line in text.text.split('\n') {
        if !line.trim().is_empty() {
            lines.push(start..start + line.len());
        }
        start += line.len() + 1;
    }
    let mut place = Rect {
        x: 0.0,
        y: 0.0,
        w: 1.0,
        h: 1.0,
    };
    lines
        .chunks(lines.len().div_ceil(most.max(1)).max(1))
        .map(|lines| {
            let range = lines[0].start..lines[lines.len() - 1].end;
            // Text without a place of its own is where the text before it was.
            if let Some(r) = text.selection_rects(range.clone()).into_iter().reduce(around) {
                place = r;
            }
            // Some screen readers take no control characters.
            let said = text
                .slice(range)
                .replace(|c: char| c.is_control(), " ")
                .trim()
                .to_string();
            (said, place)
        })
        .collect()
}

/// The smallest rectangle around both.
fn around(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    Rect {
        x,
        y,
        w: (a.x + a.w).max(b.x + b.w) - x,
        h: (a.y + a.h).max(b.y + b.h) - y,
    }
}

fn name(page: usize, text: Option<&PageText>, rtl: bool) -> String {
    let n = page + 1;
    // Some files draw letters without saying which ones they are.
    let letters = |t: &PageText| {
        let text = |paint: &SourcePaint| matches!(paint, SourcePaint::Text(_) | SourcePaint::Type3(_));
        t.paints.iter().any(|(_, paint)| text(paint))
    };
    let (en, ar) = match text {
        Some(t) if t.text.trim().is_empty() && (t.truncated || letters(t)) => {
            (", its text could not be read", "، تعذّرت قراءة نصها")
        }
        Some(t) if t.text.trim().is_empty() => (", no text", "، لا نص فيها"),
        Some(t) if t.truncated => (
            ", some of its text could not be read",
            "، تعذّرت قراءة بعض نصها",
        ),
        _ => ("", ""),
    };
    if rtl {
        format!("صفحة {n}{ar}")
    } else {
        format!("Page {n}{en}")
    }
}

/// Have the names and lines of the pages in view asked for again.
pub(crate) fn refresh(win: &ViewerWindow) {
    let ui = win.global::<ReadAloud>();
    ui.set_version(ui.get_version().wrapping_add(1));
}

fn refresh_soon(win: &slint::Weak<ViewerWindow>) {
    let _ = win.upgrade_in_event_loop(|win| refresh(&win));
}

/// Read the pages asked for, the newest first, until the window shows another file or closes.
fn reader(win: slint::Weak<ViewerWindow>) -> mpsc::Sender<Wanted> {
    let (tx, rx) = mpsc::channel::<Wanted>();
    let work = move || {
        let mut waiting: Vec<Wanted> = Vec::new();
        loop {
            if waiting.is_empty() {
                let Ok(next) = rx.recv() else { return };
                waiting.push(next);
            }
            loop {
                match rx.try_recv() {
                    Ok(next) => waiting.push(next),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }
            waiting.drain(..waiting.len().saturating_sub(MOST_WAITING));
            let Some((doc, page)) = waiting.pop() else {
                continue;
            };
            if doc.page_text(page).is_ok() {
                refresh_soon(&win);
            }
        }
    };
    if let Err(err) = std::thread::Builder::new()
        .name("wathaeq-read".to_string())
        .spawn(work)
    {
        tracing::error!(%err, "failed to start reading pages for a screen reader");
    }
    tx
}

/// Give the text of `state` to screen readers that use `win`.
pub(crate) fn bind(win: &ViewerWindow, state: &Rc<RefCell<Session>>) {
    let ui = win.global::<ReadAloud>();
    let listening = Rc::new(Cell::new(false));
    {
        let (state, listening) = (Rc::clone(state), Rc::clone(&listening));
        let weak = win.as_weak();
        let worker = OnceCell::new();
        ui.on_name(move |page, rtl, _| {
            let page = page.max(0) as usize;
            let state = state.borrow();
            let text = known(&state.doc, page);
            if text.is_none() {
                let _ = worker
                    .get_or_init(|| reader(weak.clone()))
                    .send((Arc::clone(&state.doc), page));
            }
            if !listening.replace(true) {
                // The text of some pages can be known already, from a search for example.
                refresh_soon(&weak);
            }
            name(page, text, rtl).into()
        });
    }
    let state = Rc::clone(state);
    ui.on_lines(move |page, _| {
        let page = page.max(0) as usize;
        let mut lines = Vec::new();
        if listening.get() {
            let state = state.borrow();
            if let (Some(text), Ok(info)) = (known(&state.doc, page), state.doc.page_info(page)) {
                lines.extend(parts(text, MOST_ELEMENTS).into_iter().map(|(text, r)| {
                    let r = page_rect_to_view(info, state.options.rotation, r);
                    ReadLine {
                        text: text.into(),
                        x: r.x,
                        y: r.y,
                        w: r.w,
                        h: r.h,
                    }
                }));
            }
        }
        Rc::new(VecModel::from(lines)).into()
    });
    refresh(win);
}

#[cfg(test)]
mod tests {
    use super::*;
    use wathaeq_core::GlyphBox;

    fn page(lines: &[&str]) -> PageText {
        let mut page = PageText::default();
        for (n, line) in lines.iter().enumerate() {
            for (i, c) in line.chars().enumerate() {
                let start = page.text.len();
                page.text.push(c);
                page.glyphs.push(GlyphBox {
                    byte_start: start,
                    byte_end: page.text.len(),
                    rect: Rect {
                        x: 10.0 * i as f32,
                        y: 20.0 * n as f32,
                        w: 10.0,
                        h: 12.0,
                    },
                });
            }
            page.text.push('\n');
        }
        page
    }

    #[test]
    fn lines_keep_their_order_and_place() {
        let read = parts(&page(&["Total", "  ", "المجموع\u{0}"]), 10);
        let said: Vec<_> = read.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(said, ["Total", "المجموع"]);
        let (first, last) = (read[0].1, read[1].1);
        assert_eq!((first.x, first.y, first.w, first.h), (0.0, 0.0, 50.0, 12.0));
        assert_eq!((last.y, last.h), (40.0, 12.0));
    }

    #[test]
    fn a_page_with_very_many_lines_loses_none_of_them() {
        let lines: Vec<String> = (0..25).map(|n| format!("line{n}")).collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let read = parts(&page(&lines), 10);
        assert!(read.len() <= 10, "{}", read.len());
        let said: Vec<&str> = read.iter().flat_map(|(s, _)| s.split_whitespace()).collect();
        assert_eq!(said, lines);
        assert!(parts(&page(&[]), 10).is_empty());
    }

    #[test]
    fn a_page_says_when_its_text_is_missing() {
        let full = page(&["Total"]);
        let mut cut = page(&["Total"]);
        cut.truncated = true;
        assert_eq!(name(2, None, false), "Page 3");
        assert_eq!(name(2, Some(&full), false), "Page 3");
        assert_eq!(name(2, Some(&page(&[])), false), "Page 3, no text");
        assert_eq!(name(2, Some(&page(&[])), true), "صفحة 3، لا نص فيها");
        assert!(name(2, Some(&cut), false).contains("could not be read"));
        assert!(name(2, Some(&cut), true).contains("تعذّرت"));
        // Letters are drawn, but not known.
        let mut drawn = page(&[]);
        let place = around(full.glyphs[0].rect, full.glyphs[1].rect);
        drawn.paints.push((place, SourcePaint::Text([0; 3])));
        let unread = "Page 3, its text could not be read";
        assert_eq!(name(2, Some(&drawn), false), unread);
        assert_eq!(name(2, Some(&drawn), true), "صفحة 3، تعذّرت قراءة نصها");
    }
}
