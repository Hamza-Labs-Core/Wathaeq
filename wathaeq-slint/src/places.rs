// SPDX-License-Identifier: MPL-2.0
//! Going to a page by its label or number, and back to where the reader was.

use super::{Place, Places, Session, ViewerWindow};
use slint::ComponentHandle;
use std::cell::RefCell;
use std::rc::Rc;
use wathaeq_core::{format_page_label, PageLabelRange};

/// How many places are kept.
const MOST: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Spot {
    page: usize,
    /// How far down the page the window began, in page points.
    offset: f32,
}

impl Spot {
    fn is_near(self, other: Self) -> bool {
        self.page == other.page && (self.offset - other.offset).abs() < 2.0
    }
}

/// The places a reader left. Each open file has its own.
#[derive(Default)]
pub(super) struct Trail {
    back: Vec<Spot>,
    ahead: Vec<Spot>,
    /// The page that the last search went to.
    sought: Option<usize>,
}

impl Trail {
    fn leave(&mut self, from: Spot, to: usize, search: bool) {
        // Going through the results is one step. The page beside can be the one seen most.
        let on = search && self.sought.is_some_and(|p| p.abs_diff(from.page) < 2);
        self.sought = search.then_some(to);
        if on {
            return;
        }
        self.ahead.clear();
        push(&mut self.back, from);
    }

    fn step(&mut self, ahead: bool, from: Spot, pages: usize) -> Option<Spot> {
        self.sought = None;
        let (left, other) = if ahead {
            (&mut self.ahead, &mut self.back)
        } else {
            (&mut self.back, &mut self.ahead)
        };
        // Pages can have been deleted since.
        while let Some(to) = left.pop() {
            if to.page < pages && !to.is_near(from) {
                push(other, from);
                return Some(to);
            }
        }
        None
    }
}

fn push(list: &mut Vec<Spot>, spot: Spot) {
    if list.last().is_some_and(|last| last.is_near(spot)) {
        return;
    }
    if list.len() == MOST {
        list.remove(0);
    }
    list.push(spot);
}

/// The label of a page. The ranges are in order.
fn label_of(ranges: &[PageLabelRange], page: usize) -> Option<String> {
    let at = ranges.partition_point(|r| r.start_page <= page);
    let range = ranges.get(at.checked_sub(1)?..at)?;
    Some(format_page_label(range, page)).filter(|label| !label.trim().is_empty())
}

/// Digits 0 to 9 and small letters, so that both ways to write a number find the page.
fn plain(text: &str) -> String {
    text.trim()
        .chars()
        .map(|c| match c {
            '٠'..='٩' => char::from(b'0' + (c as u32 - '٠' as u32) as u8),
            '۰'..='۹' => char::from(b'0' + (c as u32 - '۰' as u32) as u8),
            c => c,
        })
        .flat_map(char::to_lowercase)
        .collect()
}

/// The page with this label, or else with this number.
fn find(ranges: &[PageLabelRange], pages: usize, text: &str) -> Option<usize> {
    let wanted = plain(text);
    if wanted.is_empty() {
        return None;
    }
    let labelled = (0..pages)
        .find(|&page| label_of(ranges, page).is_some_and(|label| plain(&label) == wanted));
    let numbered = || wanted.parse::<usize>().ok()?.checked_sub(1);
    labelled.or_else(numbered).filter(|&page| page < pages)
}

/// The labels may be other ones now.
pub(super) fn changed(win: &ViewerWindow) {
    let ui = win.global::<Places>();
    ui.set_version(ui.get_version().wrapping_add(1));
}

pub(super) fn bind(win: &ViewerWindow, state: &Rc<RefCell<Session>>) {
    let ui = win.global::<Places>();
    ui.set_typing(false);
    changed(win);
    let s = Rc::clone(state);
    ui.on_label(move |page, _| {
        let s = s.borrow();
        let page = usize::try_from(page).unwrap_or(0);
        let label = label_of(s.edit.page_labels(), page).unwrap_or_default();
        if label == (page + 1).to_string() {
            return "".into();
        }
        label.into()
    });
    let s = Rc::clone(state);
    ui.on_find(move |text| {
        let s = s.borrow();
        find(s.edit.page_labels(), s.doc.page_count(), &text).map_or(-1, |page| page as i32)
    });
    let s = Rc::clone(state);
    ui.on_leave(move |page, offset, to, search| {
        let (Ok(page), Ok(to)) = (usize::try_from(page), usize::try_from(to)) else {
            return;
        };
        let from = Spot { page, offset };
        s.borrow_mut().trail.leave(from, to, search);
    });
    let s = Rc::clone(state);
    ui.on_step(move |ahead, page, offset| {
        let from = Spot {
            page: usize::try_from(page).unwrap_or(0),
            offset,
        };
        let mut s = s.borrow_mut();
        let pages = s.doc.page_count();
        let to = s.trail.step(ahead, from, pages);
        to.map_or(
            Place {
                page: -1,
                offset: 0.0,
            },
            |to| Place {
                page: to.page as i32,
                offset: to.offset,
            },
        )
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use wathaeq_core::PageLabelStyle;

    fn at(page: usize) -> Spot {
        Spot { page, offset: 10.0 }
    }

    #[test]
    fn back_and_forward_go_through_the_places() {
        let mut trail = Trail::default();
        assert_eq!(trail.step(false, at(0), 9), None);
        trail.leave(at(0), 3, false);
        trail.leave(at(3), 7, false);
        assert_eq!(trail.step(false, at(7), 9), Some(at(3)));
        assert_eq!(trail.step(false, at(3), 9), Some(at(0)));
        assert_eq!(trail.step(false, at(0), 9), None);
        assert_eq!(trail.step(true, at(0), 9), Some(at(3)));
        assert_eq!(trail.step(true, at(3), 9), Some(at(7)));
        // A new way ends the old one.
        assert_eq!(trail.step(false, at(7), 9), Some(at(3)));
        trail.leave(at(3), 5, false);
        assert_eq!(trail.step(true, at(5), 9), None);
        // A page that is no longer there is left out.
        trail.leave(at(8), 1, false);
        assert_eq!(trail.step(false, at(1), 6), Some(at(3)));
    }

    #[test]
    fn a_search_is_one_step() {
        let mut trail = Trail::default();
        trail.leave(at(1), 4, true);
        trail.leave(at(4), 6, true);
        trail.leave(at(5), 8, true);
        assert_eq!(trail.step(false, at(8), 9), Some(at(1)));
        assert_eq!(trail.step(false, at(1), 9), None);
        // Another search from somewhere else is a step of its own.
        trail.leave(at(1), 4, true);
        trail.leave(at(8), 2, true);
        assert_eq!(trail.step(false, at(2), 9), Some(at(8)));
    }

    #[test]
    fn only_so_many_places_are_kept() {
        let mut trail = Trail::default();
        for page in 0..MOST + 20 {
            trail.leave(at(page), page + 1, false);
        }
        assert_eq!((trail.back.len(), trail.back[0]), (MOST, at(20)));
    }

    #[test]
    fn a_label_comes_before_a_number() {
        let range = |start_page, style, prefix: &str| PageLabelRange {
            start_page,
            style,
            prefix: prefix.into(),
            start_num: 1,
        };
        let ranges = [
            range(0, PageLabelStyle::LowerRoman, ""),
            range(4, PageLabelStyle::Decimal, ""),
            range(8, PageLabelStyle::Decimal, "A-"),
        ];
        for (text, page) in [
            ("iv", Some(3)),
            (" IV ", Some(3)),
            ("1", Some(4)),
            ("٢", Some(5)),
            ("۲", Some(5)),
            ("a-2", Some(9)),
            // No page has this label, so it is a number.
            ("9", Some(8)),
            ("11", None),
            ("0", None),
            ("", None),
            ("x", None),
        ] {
            assert_eq!(find(&ranges, 10, text), page, "{text}");
        }
        assert_eq!(find(&[], 10, "٣"), Some(2));
        assert_eq!(label_of(&[], 2), None);
    }
}
