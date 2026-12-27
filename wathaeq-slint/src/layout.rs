// SPDX-License-Identifier: MPL-2.0
//! One page in a row or two side by side.

use super::{PageLayout, PageMetrics, Session, ViewerWindow};
use slint::{ComponentHandle, VecModel};
use std::cell::RefCell;
use std::rc::Rc;

/// How pages share rows. The window's `PageLayout` works the same way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Rows {
    pub(crate) two: bool,
    /// The first page stands alone.
    pub(crate) cover: bool,
}

impl Rows {
    /// The row a page is in.
    pub(crate) fn of(self, page: usize) -> usize {
        if self.two {
            (page + usize::from(self.cover)) / 2
        } else {
            page
        }
    }

    /// Give every page the offset of its row.
    pub(crate) fn lay_out(self, pages: &mut [PageMetrics]) {
        let mut offset = 0.0f32;
        let mut row = 0;
        let mut tall = 0.0f32;
        for (page, m) in pages.iter_mut().enumerate() {
            if self.of(page) != row {
                row = self.of(page);
                offset += tall;
                tall = 0.0;
            }
            tall = tall.max(m.h);
            m.offset = offset;
        }
    }
}

impl Session {
    /// The pages shown together with `page` when one row is shown at a time.
    pub(crate) fn row_mates(&self, page: usize) -> Vec<usize> {
        let row = self.rows.of(page);
        (page.saturating_sub(1)..(page + 2).min(self.doc.page_count()))
            .filter(|p| self.rows.of(*p) == row)
            .collect()
    }
}

/// Tell the window the size and place of every page.
pub(crate) fn show_sizes(win: &ViewerWindow, session: &Session) {
    let pages = session.page_metrics();
    let (w, h) = pages.first().map_or((612.0, 792.0), |m| (m.w, m.h));
    win.set_paper_width(w);
    win.set_paper_height(h);
    win.set_max_paper_width(session.max_page_width());
    let tallest = pages.iter().map(|m| m.h).fold(1.0, f32::max);
    win.global::<PageLayout>().set_tallest(tallest);
    win.set_sizes(Rc::new(VecModel::from(pages)).into());
}

/// Wire the page layout of `win` to a session that was just opened in it.
pub(crate) fn bind(win: &ViewerWindow, state: &Rc<RefCell<Session>>) {
    let ui = win.global::<PageLayout>();
    let book = Rc::clone(state);
    win.on_book_from_right(move || book.borrow().doc.reads_from_right());
    let read = move |win: &ViewerWindow, session: &mut Session| {
        // Asked once two pages are wanted, because it can take reading a few pages.
        if !std::mem::replace(&mut session.asked_direction, true) {
            let ui = win.global::<PageLayout>();
            ui.set_from_right(session.doc.reads_from_right());
            ui.set_cover(session.doc.first_page_alone());
        }
    };
    let show = move |win: &ViewerWindow, session: &mut Session| {
        let ui = win.global::<PageLayout>();
        if ui.get_two() {
            read(win, session);
        }
        session.rows = Rows {
            two: ui.get_two(),
            cover: ui.get_cover(),
        };
        show_sizes(win, session);
    };
    show(win, &mut state.borrow_mut());
    let weak = win.as_weak();
    let state = Rc::clone(state);
    ui.on_changed_layout(move || {
        let Some(win) = weak.upgrade() else { return };
        let page = win.get_current_page().max(1) - 1;
        show(&win, &mut state.borrow_mut());
        win.invoke_jump(page, 0.0);
        // The list places its rows by their old height once more, so go there again after that.
        let weak = win.as_weak();
        slint::Timer::single_shot(std::time::Duration::ZERO, move || {
            // A place restored since then (an update, a file opened again) wins over this page.
            if let Some(win) = weak.upgrade().filter(|win| !win.get_restoring_place()) {
                win.invoke_jump(page, 0.0);
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_share_rows() {
        let page = |h| PageMetrics {
            w: 100.0,
            h,
            offset: 0.0,
        };
        let mut pages = vec![page(10.0), page(30.0), page(20.0), page(5.0), page(7.0)];
        let mut offsets = |rows: Rows| {
            rows.lay_out(&mut pages);
            pages.iter().map(|m| m.offset).collect::<Vec<_>>()
        };
        let two = |cover| Rows { two: true, cover };
        assert_eq!(offsets(Rows::default()), [0., 10., 40., 60., 65.]);
        assert_eq!(offsets(two(false)), [0., 0., 30., 30., 50.]);
        assert_eq!(offsets(two(true)), [0., 10., 10., 40., 40.]);
        assert_eq!([0, 1, 2, 3, 4].map(|p| two(false).of(p)), [0, 0, 1, 1, 2]);
        assert_eq!([0, 1, 2, 3, 4].map(|p| two(true).of(p)), [0, 1, 1, 2, 2]);
    }
}
