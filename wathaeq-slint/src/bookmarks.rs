// SPDX-License-Identifier: MPL-2.0
//! The outline beside the pages: choosing, adding, naming, moving and deleting its titles.

use super::{
    page_rect_to_view, view_to_page, BookmarkStep, Bookmarks, RefreshReader, Session, ViewerWindow,
};
use slint::{ComponentHandle, SharedString, VecModel};
use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use wathaeq_core::{BookmarkMove, EditSession, Error, Rect, Result};

/// A title made from selected text ends at the last word that fits.
const FROM_TEXT: usize = 100;

/// The name of a new title, its page, and the place on that page if it is known.
type NewTitle = (String, usize, Option<(f32, f32)>);

impl Session {
    /// The titles at `index` and under it.
    fn branch(&self, index: usize) -> Option<Range<usize>> {
        let outline = self.doc.outline();
        let depth = outline.get(index)?.depth;
        let under = outline[index + 1..].iter().take_while(|o| o.depth > depth);
        Some(index..index + 1 + under.count())
    }

    /// Open every title above the one at `index`.
    fn reveal(&mut self, index: usize) {
        let outline = self.doc.outline();
        let Some(mut depth) = outline.get(index).map(|o| o.depth) else {
            return;
        };
        for i in (0..index).rev() {
            if outline[i].depth < depth {
                depth = outline[i].depth;
                self.collapsed_outline.remove(&i);
            }
        }
    }

    /// How far down its page the title at `index` leads, as the page is shown.
    fn place_shown(&self, index: usize) -> Option<f32> {
        let item = self.doc.outline().get(index)?;
        let (page, (x, y)) = (item.page?, item.at?);
        let (x, y) = (f64::from(x), f64::from(y));
        let on_page = self
            .doc
            .quad_display(page, &[x, y, x, y, x, y, x, y])
            .ok()?;
        let info = self.doc.page_info(page).ok()?;
        let y = page_rect_to_view(info, self.options.rotation, on_page).y;
        // A place that is not on the page means the page.
        let height = match self.options.rotation {
            90 | 270 => info.width,
            _ => info.height,
        };
        Some(y).filter(|y| (0.0..=height).contains(y))
    }

    /// The same point in the page's own units.
    fn on_page(&self, page: usize, x: f32, y: f32) -> Option<(f32, f32)> {
        let place = Rect {
            x,
            y,
            w: 0.0,
            h: 0.0,
        };
        let quad = self.doc.display_quad(page, place).ok()?;
        Some((quad[0] as f32, quad[1] as f32))
    }

    /// The name, page and place of a title for the selected text.
    fn title_of_selection(&self) -> Option<NewTitle> {
        let text = self.selected_text()?;
        let mut name = String::new();
        for word in text.split_whitespace() {
            if !name.is_empty() && name.chars().count() + word.chars().count() >= FROM_TEXT {
                break;
            }
            if !name.is_empty() {
                name.push(' ');
            }
            name.extend(word.chars().take(FROM_TEXT));
        }
        let (page, byte) = self.selection?.from;
        let words = self.selection_text(page).ok()?;
        let first = words.glyphs.iter().find(|g| g.byte_end > byte);
        let at = first.and_then(|g| self.on_page(page, 0.0, g.rect.y));
        (!name.is_empty()).then_some((name, page, at))
    }
}

struct Pane {
    state: Rc<RefCell<Session>>,
    refresh: RefreshReader,
    installing: Arc<AtomicBool>,
    /// The name in the field when it opened.
    was: RefCell<SharedString>,
}

impl Pane {
    /// Change the outline and show it. `edit` gives the title to choose then, and where each one
    /// that was closed is after the change.
    fn change(
        &self,
        win: &ViewerWindow,
        edit: impl FnOnce(&mut EditSession) -> Result<Option<usize>>,
        moved: impl Fn(usize, usize) -> Option<usize>,
    ) -> bool {
        if self.installing.load(Ordering::SeqCst) {
            return false;
        }
        let mut s = self.state.borrow_mut();
        // Other changes that do not show yet are more than titles.
        let shown = s.edit.revision() == s.doc_revision;
        let new = match edit(&mut s.edit) {
            Ok(Some(new)) => new,
            Ok(None) => return false,
            Err(err) => {
                tracing::warn!(%err, "the outline cannot be changed");
                let text = match (err, win.get_rtl()) {
                    (Error::EncryptionUnsupported(_), true) => {
                        "لا يسمح صاحب هذا الملف بتغيير عناوينه."
                    }
                    (Error::EncryptionUnsupported(_), false) => {
                        "The author of this file does not allow its titles to be changed."
                    }
                    (_, true) => "لا يمكن تغيير عناوين هذا الملف.",
                    (_, false) => "The titles of this file can't be changed.",
                };
                win.set_error_text(text.into());
                return false;
            }
        };
        let closed = std::mem::take(&mut s.collapsed_outline);
        if shown {
            s.title_view = s.edit.bookmark_view(&s.doc, |i| moved(i, new));
        }
        (self.refresh)(win, &mut s);
        s.collapsed_outline = closed.into_iter().filter_map(|i| moved(i, new)).collect();
        let count = s.doc.outline().len();
        let chosen = new.min(count.saturating_sub(1));
        s.reveal(chosen);
        let chosen = if count == 0 { -1 } else { chosen as i32 };
        win.global::<Bookmarks>().set_chosen(chosen);
        show(win, &s);
        true
    }
}

fn show(win: &ViewerWindow, s: &Session) {
    win.set_outline(Rc::new(VecModel::from(s.visible_outline())).into());
}

fn chosen(win: &ViewerWindow) -> Option<usize> {
    usize::try_from(win.global::<Bookmarks>().get_chosen()).ok()
}

/// Where the title at `i` is after `block` moved so that it begins at `new`.
fn after_move(i: usize, block: &Range<usize>, new: usize) -> usize {
    if block.contains(&i) {
        return new + i - block.start;
    }
    let without = if i >= block.end { i - block.len() } else { i };
    if without >= new {
        without + block.len()
    } else {
        without
    }
}

/// Take the name that is being written, as before a save or when the window closes.
pub(crate) fn settle(win: &ViewerWindow) {
    if settle_name(win) {
        // The field that had the keyboard is gone.
        let ui = win.global::<Bookmarks>();
        ui.set_back(ui.get_back().wrapping_add(1));
    }
}

/// [`settle`] for what takes the keyboard itself. True when a name was being written.
pub(crate) fn settle_name(win: &ViewerWindow) -> bool {
    let ui = win.global::<Bookmarks>();
    let writing = ui.get_editing() >= 0;
    if writing {
        ui.invoke_settle(true);
    }
    writing
}

/// Take the text of a comment first: it loads the file again, which closes the name field.
fn keep_comment(win: &ViewerWindow) {
    let ui = win.global::<crate::Markup>();
    if !ui.get_replying() {
        ui.invoke_commit();
    }
}

pub(crate) fn bind(
    win: &ViewerWindow,
    state: &Rc<RefCell<Session>>,
    refresh: &RefreshReader,
    installing: &Arc<AtomicBool>,
    can_save: bool,
) {
    let ui = win.global::<Bookmarks>();
    ui.set_available(can_save);
    ui.set_chosen(-1);
    ui.set_editing(-1);
    let pane = Rc::new(Pane {
        state: Rc::clone(state),
        refresh: Rc::clone(refresh),
        installing: Arc::clone(installing),
        was: RefCell::default(),
    });

    let (weak, p) = (win.as_weak(), Rc::clone(&pane));
    ui.on_add(move |page, offset| {
        let Some(win) = weak.upgrade() else { return };
        keep_comment(&win);
        win.global::<Bookmarks>().invoke_settle(true);
        let (name, page, at) = {
            let s = p.state.borrow();
            s.title_of_selection().unwrap_or_else(|| {
                let page = usize::try_from(page).unwrap_or(0);
                let name = if win.get_rtl() { "صفحة" } else { "Page" };
                let at = s.doc.page_info(page).ok().and_then(|info| {
                    let (x, y) = view_to_page(info, s.options.rotation, 0.0, offset.max(0.0));
                    s.on_page(page, x, y)
                });
                (format!("{name} {}", page + 1), page, at)
            })
        };
        let after = chosen(&win);
        let added = p.change(
            &win,
            |edit| edit.add_bookmark(after, &name, page, at).map(Some),
            |i, new| Some(if i >= new { i + 1 } else { i }),
        );
        if added {
            win.global::<Bookmarks>().invoke_edit();
        }
    });

    let (weak, p) = (win.as_weak(), Rc::clone(&pane));
    ui.on_edit(move || {
        let Some(win) = weak.upgrade() else { return };
        keep_comment(&win);
        win.global::<Bookmarks>().invoke_settle(true);
        let ui = win.global::<Bookmarks>();
        let s = p.state.borrow();
        let item = chosen(&win).and_then(|i| s.doc.outline().get(i));
        if let Some(item) = item.filter(|_| !p.installing.load(Ordering::SeqCst)) {
            let name = SharedString::from(item.title.as_str());
            p.was.replace(name.clone());
            ui.set_draft(name);
            ui.set_editing(ui.get_chosen());
        }
    });

    let (weak, p) = (win.as_weak(), Rc::clone(&pane));
    ui.on_settle(move |keep| {
        let Some(win) = weak.upgrade() else { return };
        let ui = win.global::<Bookmarks>();
        let Ok(index) = usize::try_from(ui.get_editing()) else {
            return;
        };
        // First, because the field that goes away asks again.
        ui.set_editing(-1);
        let name = ui.get_draft();
        let same = name == *p.was.borrow();
        // A title without a name keeps the one it had.
        if keep && !same && !name.trim().is_empty() {
            p.change(
                &win,
                |edit| edit.rename_bookmark(index, &name).map(|()| Some(index)),
                |i, _| Some(i),
            );
        }
    });

    let (weak, p) = (win.as_weak(), Rc::clone(&pane));
    ui.on_move(move |step| {
        let Some(win) = weak.upgrade() else { return };
        win.global::<Bookmarks>().invoke_settle(true);
        let Some(index) = chosen(&win) else { return };
        let Some(block) = p.state.borrow().branch(index) else {
            return;
        };
        let to = match step {
            BookmarkStep::Up => BookmarkMove::Up,
            BookmarkStep::Down => BookmarkMove::Down,
            BookmarkStep::Inward => BookmarkMove::In,
            BookmarkStep::Outward => BookmarkMove::Out,
        };
        p.change(
            &win,
            |edit| edit.move_bookmark(index, to),
            |i, new| Some(after_move(i, &block, new)),
        );
    });

    let (weak, p) = (win.as_weak(), Rc::clone(&pane));
    ui.on_delete(move || {
        let Some(win) = weak.upgrade() else { return };
        win.global::<Bookmarks>().set_editing(-1);
        let Some(index) = chosen(&win) else { return };
        let Some(block) = p.state.borrow().branch(index) else {
            return;
        };
        p.change(
            &win,
            |edit| edit.delete_bookmark(index).map(|()| Some(index)),
            |i, _| match i {
                i if block.contains(&i) => None,
                i if i >= block.end => Some(i - block.len()),
                i => Some(i),
            },
        );
    });

    let (weak, s) = (win.as_weak(), Rc::clone(state));
    ui.on_step(move |by| {
        let Some(win) = weak.upgrade() else { return -1 };
        let rows = s.borrow().visible_outline();
        if rows.is_empty() {
            return -1;
        }
        let ui = win.global::<Bookmarks>();
        let now = rows.iter().position(|r| r.index == ui.get_chosen());
        let last = rows.len() - 1;
        let next = match now {
            Some(i) if by < 0 => i.saturating_sub(1),
            Some(i) if by > 0 => (i + 1).min(last),
            Some(i) => i,
            None if by == 0 => return -1,
            None => 0,
        };
        next as i32
    });

    let s = Rc::clone(state);
    ui.on_offset(move |index| {
        let index = usize::try_from(index).unwrap_or(usize::MAX);
        let place = s.try_borrow().ok().and_then(|s| s.place_shown(index));
        place.unwrap_or(0.0).max(0.0)
    });
}

/// Titles that closed and the chosen one belong to an outline that is not there any more.
pub(crate) fn forget(win: &ViewerWindow, count: usize) {
    let ui = win.global::<Bookmarks>();
    if ui.get_chosen() >= count as i32 {
        ui.set_chosen(-1);
    }
    // The name was for a title of the outline before, and must not go to another one.
    ui.set_editing(-1);
}

#[cfg(test)]
mod tests {
    use super::after_move;

    #[test]
    fn a_closed_title_stays_closed_where_it_goes() {
        // 0 1 2 3 4 with 1..3 moved behind 4: 0 3 4 1 2.
        let down: Vec<usize> = (0..5).map(|i| after_move(i, &(1..3), 3)).collect();
        assert_eq!(down, [0, 3, 4, 1, 2]);
        // 3..5 moved before 1: 0 3 4 1 2.
        let up: Vec<usize> = (0..5).map(|i| after_move(i, &(3..5), 1)).collect();
        assert_eq!(up, [0, 3, 4, 1, 2]);
        let stay: Vec<usize> = (0..5).map(|i| after_move(i, &(1..3), 1)).collect();
        assert_eq!(stay, [0, 1, 2, 3, 4]);
    }
}
