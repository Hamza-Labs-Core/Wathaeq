// SPDX-License-Identifier: MPL-2.0
//! Going to a page by its label or number, and back to where the reader was.

use super::{Place, Places, Session, ViewerWindow};
use i_slint_core::{items::AccessibleRole, window::WindowInner};
use slint::ComponentHandle;
use std::cell::RefCell;
use std::rc::Rc;
use wathaeq_core::{format_page_label, PageLabelRange};

/// How many places are kept.
const MOST: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Spot {
    /// The page's id, which stays with it when pages are moved, added or deleted.
    page: u64,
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
    /// Goes from a spot on this page to another page.
    fn leave(&mut self, from: Spot, page: usize, to: usize, search: bool) {
        // Going through the results is one step. The page beside can be the one seen most.
        let on = search && self.sought.is_some_and(|p| p.abs_diff(page) < 2);
        self.sought = search.then_some(to);
        if on {
            return;
        }
        self.ahead.clear();
        push(&mut self.back, from);
    }

    /// The spot to go to, and where its page is now.
    fn step(
        &mut self,
        ahead: bool,
        from: Spot,
        place_of: impl Fn(u64) -> Option<usize>,
    ) -> Option<(usize, f32)> {
        self.sought = None;
        let (left, other) = if ahead {
            (&mut self.ahead, &mut self.back)
        } else {
            (&mut self.back, &mut self.ahead)
        };
        // Pages can have been deleted since.
        while let Some(to) = left.pop() {
            if to.is_near(from) {
                continue;
            }
            if let Some(page) = place_of(to.page) {
                push(other, from);
                return Some((page, to.offset));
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

/// The page with this label, or else with this number. Two pages can have one label, so it
/// looks from the page the reader is on.
fn find(ranges: &[PageLabelRange], pages: usize, from: usize, text: &str) -> Option<usize> {
    let wanted = plain(text);
    if wanted.is_empty() {
        return None;
    }
    let from = from.min(pages);
    let labelled = (from..pages)
        .chain(0..from)
        .find(|&page| label_of(ranges, page).is_some_and(|label| plain(&label) == wanted));
    let numbered = || wanted.parse::<usize>().ok()?.checked_sub(1);
    labelled.or_else(numbered).filter(|&page| page < pages)
}

/// The labels may be other ones now.
pub(super) fn changed(win: &ViewerWindow) {
    let ui = win.global::<Places>();
    ui.set_version(ui.get_version().wrapping_add(1));
}

/// Nothing has the keyboard: what had it is gone, or is a field that let it go because another
/// program is in front.
fn unheld(win: &ViewerWindow) -> bool {
    let window = WindowInner::from_pub(win.window());
    if !window.active_popups().is_empty() {
        return false;
    }
    let holder = window.focus_item.borrow().upgrade();
    // Not by the type of the item: that compares addresses, which differ on macOS.
    holder.is_none_or(|item| {
        item.accessible_role() == AccessibleRole::TextInput && !window.text_input_focused()
    })
}

pub(super) fn bind(win: &ViewerWindow, state: &Rc<RefCell<Session>>) {
    let ui = win.global::<Places>();
    if ui.get_typing() {
        ui.set_typing(false);
        win.invoke_focus_viewer();
    }
    let weak = win.as_weak();
    ui.on_unheld(move || weak.upgrade().is_some_and(|win| unheld(&win)));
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
    ui.on_find(move |text, page| {
        let s = s.borrow();
        let from = usize::try_from(page).unwrap_or(0);
        find(s.edit.page_labels(), s.doc.page_count(), from, &text).map_or(-1, |page| page as i32)
    });
    let s = Rc::clone(state);
    ui.on_leave(move |page, offset, to, search| {
        let (Ok(page), Ok(to)) = (usize::try_from(page), usize::try_from(to)) else {
            return;
        };
        let mut s = s.borrow_mut();
        let Some(id) = s.edit.page_id(page) else {
            return;
        };
        s.trail.leave(Spot { page: id, offset }, page, to, search);
    });
    let s = Rc::clone(state);
    ui.on_step(move |ahead, page, offset| {
        let mut s = s.borrow_mut();
        let Session { trail, edit, .. } = &mut *s;
        let to = usize::try_from(page)
            .ok()
            .and_then(|page| edit.page_id(page))
            .and_then(|page| trail.step(ahead, Spot { page, offset }, |id| edit.page_with_id(id)));
        let (page, offset) = to.map_or((-1, 0.0), |(page, offset)| (page as i32, offset));
        Place { page, offset }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use wathaeq_core::PageLabelStyle;

    fn at(page: u64) -> Spot {
        Spot { page, offset: 10.0 }
    }

    /// Leave a page of a file whose pages are where they were.
    fn leave(trail: &mut Trail, page: u64, to: usize, search: bool) {
        trail.leave(at(page), page as usize, to, search);
    }

    /// The page gone to in a file with this many pages.
    fn step(trail: &mut Trail, ahead: bool, page: u64, pages: usize) -> Option<usize> {
        let there = |id: u64| Some(id as usize).filter(|&id| id < pages);
        trail.step(ahead, at(page), there).map(|(page, _)| page)
    }

    #[test]
    fn back_and_forward_go_through_the_places() {
        let mut trail = Trail::default();
        assert_eq!(step(&mut trail, false, 0, 9), None);
        leave(&mut trail, 0, 3, false);
        leave(&mut trail, 3, 7, false);
        assert_eq!(step(&mut trail, false, 7, 9), Some(3));
        assert_eq!(step(&mut trail, false, 3, 9), Some(0));
        assert_eq!(step(&mut trail, false, 0, 9), None);
        assert_eq!(step(&mut trail, true, 0, 9), Some(3));
        assert_eq!(step(&mut trail, true, 3, 9), Some(7));
        // A new way ends the old one.
        assert_eq!(step(&mut trail, false, 7, 9), Some(3));
        leave(&mut trail, 3, 5, false);
        assert_eq!(step(&mut trail, true, 5, 9), None);
        // A page that is no longer there is left out.
        leave(&mut trail, 8, 1, false);
        assert_eq!(step(&mut trail, false, 1, 6), Some(3));
    }

    #[test]
    fn a_search_is_one_step() {
        let mut trail = Trail::default();
        leave(&mut trail, 1, 4, true);
        leave(&mut trail, 4, 6, true);
        leave(&mut trail, 5, 8, true);
        assert_eq!(step(&mut trail, false, 8, 9), Some(1));
        assert_eq!(step(&mut trail, false, 1, 9), None);
        // Another search from somewhere else is a step of its own.
        leave(&mut trail, 1, 4, true);
        leave(&mut trail, 8, 2, true);
        assert_eq!(step(&mut trail, false, 2, 9), Some(8));
    }

    #[test]
    fn a_place_stays_with_its_page() {
        let mut trail = Trail::default();
        leave(&mut trail, 1, 3, false);
        leave(&mut trail, 2, 3, false);
        // Page 2 was deleted and page 1 is the fifth now.
        let there = |id| (id == 1).then_some(4);
        assert_eq!(trail.step(false, at(3), there), Some((4, 10.0)));
    }

    #[test]
    fn of_two_pages_with_one_label_the_next_one_is_found() {
        let range = |start_page| PageLabelRange {
            start_page,
            style: PageLabelStyle::Decimal,
            prefix: String::new(),
            start_num: 1,
        };
        let ranges = [range(0), range(3), range(6)];
        for (from, page) in [(0, 1), (1, 1), (2, 4), (5, 7), (8, 1)] {
            assert_eq!(find(&ranges, 9, from, "2"), Some(page), "{from}");
        }
    }

    #[test]
    fn only_so_many_places_are_kept() {
        let mut trail = Trail::default();
        for page in 0..MOST as u64 + 20 {
            leave(&mut trail, page, page as usize + 1, false);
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
            assert_eq!(find(&ranges, 10, 0, text), page, "{text}");
        }
        assert_eq!(find(&[], 10, 9, "٣"), Some(2));
        assert_eq!(label_of(&[], 2), None);
    }
}
