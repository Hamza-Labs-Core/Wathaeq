// SPDX-License-Identifier: MPL-2.0
//! Text typed straight onto a page through the window.

use super::{
    markup::{pdf_date, Action, Desk},
    page_rect_to_view,
    sign::upright,
    view_to_page, Session, Signing, ViewerWindow, Writing, WritingRoom,
};
use slint::{Color, ComponentHandle, Model};
use std::{rc::Rc, sync::atomic::Ordering};
use wathaeq_core::{
    measure_text, typed_text, untypable_letters, EditSession, Error, Mark, MarkId, Quad, Rect,
    Result, MAX_MARK_TEXT, TEXT_SIZES,
};

/// Narrower than this, a line would hold hardly more than a letter.
const NARROWEST: f32 = 40.0;

/// Where the open field stands.
#[derive(Clone, Copy, Default)]
pub(crate) struct Place {
    page: usize,
    /// The text that is changed, or a new one.
    id: Option<MarkId>,
    /// The left and right edge a line can reach, in points of the view.
    left: f32,
    right: f32,
    top: f32,
    /// How wide the lines were when they were broken before.
    width: Option<f32>,
}

fn right_to_left(text: &str, rtl: bool) -> bool {
    let mut letters = text.chars().filter(|c| c.is_alphabetic()).peekable();
    if letters.peek().is_none() {
        return rtl;
    }
    // As the page is written: one such letter makes the text begin at the right.
    letters.any(|c| matches!(c as u32, 0x0590..=0x08FF | 0xFB1D..=0xFEFC))
}

/// The room that words need. Letters that the font lacks count like others until they are typed
/// onto the page.
fn measured(text: &str, size: f32, limit: f32) -> (f32, f32) {
    // More than this is refused, and would only take time here.
    let text: String = typed_text(text).chars().take(MAX_MARK_TEXT).collect();
    let measure = |text: &str| measure_text(text, size, Some(limit));
    measure(&text)
        .or_else(|_| {
            let lacking = untypable_letters(&text)?;
            let plain: String = text
                .chars()
                .map(|c| if lacking.contains(&c) { 'n' } else { c })
                .collect();
            measure(&plain)
        })
        .unwrap_or((limit, size * 2.0))
}

impl Session {
    /// Width and height of a page as it is seen.
    fn seen_size(&self, page: usize) -> Result<(f32, f32)> {
        let info = self.doc.page_info(page)?;
        Ok(if self.options.rotation.is_multiple_of(180) {
            (info.width, info.height)
        } else {
            (info.height, info.width)
        })
    }

    /// The corners on the paper of a box of the turned view.
    fn quad_of(&self, page: usize, to: Rect) -> Result<Quad> {
        let info = self.doc.page_info(page)?;
        let (ax, ay) = view_to_page(info, self.options.rotation, to.x, to.y);
        let (bx, by) = view_to_page(info, self.options.rotation, to.x + to.w, to.y + to.h);
        let rect = Rect {
            x: ax.min(bx),
            y: ay.min(by),
            w: (ax - bx).abs(),
            h: (ay - by).abs(),
        };
        self.doc.display_quad(page, rect)
    }

    /// Type text onto a page, in this box of the turned view.
    pub fn type_text(
        &mut self,
        page: usize,
        to: Rect,
        text: &str,
        size: f32,
        color: [u8; 3],
        author: &str,
    ) -> Result<MarkId> {
        let quad = upright(self.quad_of(page, to)?, self.options.rotation);
        let id = self
            .edit
            .add_text(page, quad, text, size, color, author.trim(), &pdf_date())?;
        self.select_comment(Some(id));
        Ok(id)
    }

    /// Change typed text. Lines that were not broken stay whole while the page has room.
    pub fn retype(&mut self, id: MarkId, text: &str, size: f32, color: [u8; 3]) -> Result<bool> {
        let Some((old, was)) = self.typed(id) else {
            return Ok(false);
        };
        let (quad, _) = self.refit(&old, was, text, size);
        self.edit
            .change_text(id, quad, text, size, color, &pdf_date())
    }

    /// Text that waits for the answer to a question, in a copy of the document. Whether it is there.
    pub(crate) fn write_into(
        &mut self,
        copy: &mut EditSession,
        action: &Action,
        author: &str,
    ) -> bool {
        let date = pdf_date();
        match action {
            Action::Type(page, to, text, size, color) => {
                let rotation = self.options.rotation;
                let quad = self.quad_of(*page, *to).map(|quad| upright(quad, rotation));
                quad.and_then(|quad| {
                    copy.add_text(*page, quad, text, *size, *color, author.trim(), &date)
                })
                .is_ok()
            }
            Action::Retype(id, text, size, color) => {
                let Some((old, was)) = self.typed(*id) else {
                    return false;
                };
                let (quad, _) = self.refit(&old, was, text, *size);
                copy.change_text(*id, quad, text, *size, *color, &date)
                    .is_ok()
            }
            _ => false,
        }
    }

    /// The box of typed text with other words or another size, and whether that is too high for
    /// the page.
    fn refit(&self, old: &Mark, was: f32, text: &str, size: f32) -> (Quad, bool) {
        let quad = old.quads[0];
        let wide = width_of(&quad);
        let limit = if is_broken(old, was, wide) {
            wide * (size / was)
        } else {
            f32::INFINITY
        };
        let right = right_to_left(text, false);
        let (a, b, below) = ((quad[0], quad[1]), (quad[2], quad[3]), (quad[4], quad[5]));
        let (from, to) = if right { (b, a) } else { (a, b) };
        let room = self.room_towards(old.page, from, to).max(wide);
        let (w, h) = measured(text, size, limit.min(room));
        let h = h + if old.kind == wathaeq_core::MarkKind::Callout {
            26.
        } else {
            0.
        };
        let mut quad = resized(quad, w, right);
        // Up a little when more lines would leave the page.
        let tall = (a.0 - below.0).hypot(a.1 - below.1) as f32;
        let under = self.room_towards(old.page, a, below);
        let above = self.room_towards(old.page, below, a) - tall;
        let over = (h - under).min(above);
        if over > 0.0 {
            let high = (below.0 - a.0).hypot(below.1 - a.1).max(0.01);
            let part = f64::from(over) / high;
            for point in quad.as_chunks_mut::<2>().0 {
                point[0] -= (below.0 - a.0) * part;
                point[1] -= (below.1 - a.1) * part;
            }
        }
        // Text that is too high already can still be made shorter.
        (quad, h > (under + above).max(tall) + 0.5)
    }

    /// Why typed text can't get these words, as it is said to the person.
    pub(crate) fn unfit(&mut self, id: MarkId, text: &str, size: f32, rtl: bool) -> Option<String> {
        let (old, was) = self.typed(id)?;
        let text = typed_text(text);
        problem(&text, rtl).or_else(|| {
            let (_, too_high) = self.refit(&old, was, &text, size);
            too_high.then(|| higher_than_page(rtl))
        })
    }

    /// The same for the words of typed text that are changed in the list at the side.
    pub(crate) fn unfit_words(&mut self, id: MarkId, text: &str, rtl: bool) -> Option<String> {
        let (_, size) = self.typed(id)?;
        self.unfit(id, text, size, rtl)
    }

    /// Move typed text to a box of the turned view. Its letters grow with the box.
    pub(crate) fn move_text(&mut self, id: MarkId, to: Rect) -> Result<bool> {
        let Some((old, was)) = self.typed(id) else {
            return Ok(false);
        };
        let Some(from) = self.view_rects(&old).first().copied() else {
            return Ok(false);
        };
        let by = to.w / from.w.max(0.1);
        let size = if (by - 1.0).abs() < 0.005 {
            was
        } else {
            ((was * by * 10.0).round() / 10.0).clamp(TEXT_SIZES.0, TEXT_SIZES.1)
        };
        let quad = upright_like(&old.quads[0], self.quad_of(old.page, to)?);
        let quad = if size == was {
            quad
        } else {
            // The space around the letters does not grow, so the lines stay as they are.
            let w = (width_of(&old.quads[0]) - 4.0) * (size / was) + 4.2;
            resized(quad, w, right_to_left(&old.text, false))
        };
        let color = old.color.unwrap_or_default();
        self.edit
            .change_text(id, quad, &old.text, size, color, &pdf_date())
    }

    /// Text that this app typed, and the height of its letters.
    fn typed(&mut self, id: MarkId) -> Option<(Mark, f32)> {
        let mark = self.comments().iter().find(|m| m.id == id)?.clone();
        let size = mark.size?;
        (!mark.quads.is_empty()).then_some((mark, size))
    }

    /// How far it is to the edge of the page from the first point, on the way to the second.
    fn room_towards(&self, page: usize, from: (f64, f64), to: (f64, f64)) -> f32 {
        let at = |(x, y): (f64, f64)| {
            let point = [x, y, x, y, x, y, x, y];
            self.doc.quad_display(page, &point).map(|r| (r.x, r.y))
        };
        let (Ok(info), Ok(from), Ok(to)) = (self.doc.page_info(page), at(from), at(to)) else {
            return 0.0;
        };
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        let room = match (dx.abs() > dy.abs(), dx > 0.0, dy > 0.0) {
            (true, true, _) => info.width - from.0,
            (true, false, _) => from.0,
            (false, _, true) => info.height - from.1,
            (false, _, false) => from.1,
        };
        room.max(0.0)
    }
}

/// How long the lines of a box can be.
fn width_of(quad: &Quad) -> f32 {
    (quad[2] - quad[0]).hypot(quad[3] - quad[1]) as f32
}

/// Its lines were broken to fit a width.
fn is_broken(old: &Mark, size: f32, wide: f32) -> bool {
    measure_text(&old.text, size, None).is_ok_and(|(natural, _)| natural > wide + 1.0)
}

/// The box with this width, and the side where its lines begin where it was.
fn resized(quad: Quad, w: f32, right: bool) -> Quad {
    let [ax, ay, bx, by, cx, cy, dx, dy] = quad;
    let long = (bx - ax).hypot(by - ay).max(0.01);
    let part = f64::from(w) / long;
    let along = ((bx - ax) * part, (by - ay) * part);
    if right {
        [
            bx - along.0,
            by - along.1,
            bx,
            by,
            dx - along.0,
            dy - along.1,
            dx,
            dy,
        ]
    } else {
        [
            ax,
            ay,
            ax + along.0,
            ay + along.1,
            cx,
            cy,
            cx + along.0,
            cy + along.1,
        ]
    }
}

/// The corners of `new` in the order in which the writing of `old` sees them.
fn upright_like(old: &Quad, new: Quad) -> Quad {
    let (dx, dy) = (old[2] - old[0], old[3] - old[1]);
    let xs = [new[0], new[2], new[4], new[6]];
    let ys = [new[1], new[3], new[5], new[7]];
    let (x0, x1) = (
        xs.iter().copied().fold(f64::MAX, f64::min),
        xs.iter().copied().fold(f64::MIN, f64::max),
    );
    let (y0, y1) = (
        ys.iter().copied().fold(f64::MAX, f64::min),
        ys.iter().copied().fold(f64::MIN, f64::max),
    );
    if dx.abs() >= dy.abs() {
        if dx >= 0.0 {
            [x0, y1, x1, y1, x0, y0, x1, y0]
        } else {
            [x1, y0, x0, y0, x1, y1, x0, y1]
        }
    } else if dy > 0.0 {
        [x0, y0, x0, y1, x1, y0, x1, y1]
    } else {
        [x1, y1, x1, y0, x0, y1, x0, y0]
    }
}

/// A sign that shows nothing by itself, so that it has to be named by its number.
fn is_unseen(c: char) -> bool {
    c.is_whitespace()
        || c.is_control()
        || matches!(
            c as u32,
            0xAD | 0x34F
                | 0x61C
                | 0x115F
                | 0x1160
                | 0x17B4
                | 0x17B5
                | 0x180B..=0x180F
                | 0x200B..=0x200F
                | 0x202A..=0x202E
                | 0x2060..=0x206F
                | 0x3164
                | 0xE000..=0xF8FF
                | 0xFE00..=0xFE0F
                | 0xFEFF
                | 0xFFA0
                | 0xFFF0..=0xFFFF
                | 0xE0000..=0x10FFFF
        )
}

/// Said when words can't be typed onto any page: there are too many, or the font lacks a letter.
fn problem(text: &str, rtl: bool) -> Option<String> {
    let count = text.chars().count();
    if count > MAX_MARK_TEXT {
        return Some(if rtl {
            format!(
                "النص طويل جدًا: عدد أحرفه {count}، والحد الأقصى {MAX_MARK_TEXT}. اختصره أو قسّمه."
            )
        } else {
            format!(
                "The text is too long: it has {count} characters, and {MAX_MARK_TEXT} is the most. Shorten it or split it."
            )
        });
    }
    let letter = *untypable_letters(text).ok()?.first()?;
    let code = u32::from(letter);
    Some(if is_unseen(letter) {
        if rtl {
            format!("في النص رمز لا يمكن عرضه (U+{code:04X}) ولا يتضمنه خط هذه الأداة. احذفه أو أعد كتابة النص حوله.")
        } else {
            format!(
                "The text has a character that can't be shown (U+{code:04X}), and the font for typed text doesn't have it. Take it out or type the words around it again."
            )
        }
    } else if rtl {
        format!("لا يتضمن خط هذه الأداة الحرف «{letter}». احذفه أو اكتب غيره.")
    } else {
        format!(
            "The font for typed text doesn't have “{letter}”. Take it out or write something else."
        )
    })
}

fn higher_than_page(rtl: bool) -> String {
    if rtl {
        "النص أطول من الصفحة. صغّر حجمه أو اختصره."
    } else {
        "The text is taller than the page. Make it smaller or shorten it."
    }
    .into()
}

/// The same when the lines are short because the text begins near the side of the page.
fn higher_beside_edge(rtl: bool) -> String {
    if rtl {
        "النص أطول من الصفحة لأن أسطره قصيرة هنا. ابدأه أبعد عن حافة الصفحة، أو صغّر حجمه أو اختصره."
    } else {
        "The text is taller than the page, because its lines are short here. Begin it further from the edge, make it smaller or shorten it."
    }
    .into()
}

/// Said when the file does not take the words.
pub(crate) fn failure(err: &Error, rtl: bool) -> String {
    if rtl {
        "تعذّر وضع النص على الصفحة.".into()
    } else {
        format!("The text couldn't be put on the page ({err}).")
    }
}

/// Put the words of the open field on the page. True when that is not possible yet, and the
/// field is still open.
pub(crate) fn is_stuck(win: &ViewerWindow) -> bool {
    let ui = win.global::<Writing>();
    // Then nobody can see the field to help it. It comes to the last page, once.
    let lost = ui.get_page() >= win.get_pages();
    if ui.get_open() {
        ui.invoke_finish(false);
    }
    ui.get_open() && !lost
}

/// Before the pages change: put what is being typed in its place. False when that is not possible
/// and the pages have to stay as they are.
pub(crate) fn make_way(win: &ViewerWindow) -> bool {
    if is_stuck(win) {
        return false;
    }
    super::bookmarks::settle(win);
    true
}

/// Show the size and colour of the selected text in the bar.
pub(crate) fn sync(win: &ViewerWindow, session: &Session) {
    let ui = win.global::<Writing>();
    let mark = session.selected_mark().filter(|m| m.size.is_some());
    win.global::<Signing>().set_text(mark.is_some());
    if let (Some(mark), false) = (mark, ui.get_open()) {
        ui.set_size(mark.size.unwrap_or(14.0));
        let ink = mark.color.and_then(|[r, g, b]| {
            let color = Color::from_rgb_u8(r, g, b);
            ui.get_inks().iter().position(|c| c == color)
        });
        ui.set_ink(ink.map_or(-1, |i| i as i32));
    }
}

fn style(win: &ViewerWindow, old: Option<[u8; 3]>) -> (f32, [u8; 3]) {
    let ui = win.global::<Writing>();
    let ink = usize::try_from(ui.get_ink())
        .ok()
        .and_then(|i| ui.get_inks().row_data(i))
        .map(|c| [c.red(), c.green(), c.blue()]);
    let color = ink.or(old).unwrap_or([27, 27, 31]);
    (ui.get_size(), color)
}

/// Open the field at a point of the view, or in the middle of the lines when `x` is negative.
pub(crate) fn begin(desk: &Desk, win: &ViewerWindow, page: usize, x: f32, y: f32) {
    let ui = win.global::<Writing>();
    if ui.get_open() {
        return;
    }
    let Ok((wide, high)) = desk.parts.state.borrow().seen_size(page) else {
        return;
    };
    if ui.get_ink() < 0 {
        ui.set_ink(0);
    }
    open(
        desk,
        win,
        place_at(page, (wide, high), x, y, ui.get_size()),
        "",
    );
}

fn place_at(page: usize, (wide, high): (f32, f32), x: f32, y: f32, size: f32) -> Place {
    let (left, right) = if x < 0.0 {
        (wide * 0.12, wide * 0.88)
    } else {
        (x.min(wide - NARROWEST).max(0.0), x.max(NARROWEST).min(wide))
    };
    Place {
        page,
        id: None,
        left,
        right,
        // The letters stand where the click was, not below it.
        top: (y - size * 0.75).clamp(0.0, (high - size * 1.5).max(0.0)),
        width: None,
    }
}

impl Session {
    /// Where the field stands that changes this text, and its words.
    fn place_of(&mut self, id: MarkId) -> Option<(Place, String)> {
        let (mark, size) = self.typed(id)?;
        let r = *self.view_rects(&mark).first()?;
        let wide = width_of(&mark.quads[0]);
        let place = Place {
            page: mark.page,
            id: Some(mark.id),
            left: r.x,
            right: r.x + r.w,
            top: r.y,
            width: is_broken(&mark, size, wide).then_some(wide),
        };
        mark.can_edit_text.then_some((place, mark.text))
    }
}

/// Open the field in the place of the selected text.
pub(crate) fn edit(desk: &Desk, win: &ViewerWindow, id: MarkId) {
    if win.global::<Writing>().get_open() {
        return;
    }
    let found = desk.parts.state.borrow_mut().place_of(id);
    if let Some((place, text)) = found {
        open(desk, win, place, &text);
    }
}

fn open(desk: &Desk, win: &ViewerWindow, place: Place, text: &str) {
    stand(desk, win, place);
    let ui = win.global::<Writing>();
    ui.set_draft(text.into());
    ui.set_unwritten(false);
    ui.set_open(true);
}

fn stand(desk: &Desk, win: &ViewerWindow, place: Place) {
    let ui = win.global::<Writing>();
    desk.typing.set(place);
    ui.set_page(place.page as i32);
    ui.set_left(place.left);
    ui.set_right(place.right);
    ui.set_top(place.top);
}

/// The view was turned while the words could not go onto the page: the field stays where it was
/// on the paper. `from` is the rotation before.
fn turned(desk: &Desk, from: u16) {
    let Some(win) = desk.weak.upgrade() else {
        return;
    };
    let ui = win.global::<Writing>();
    if !ui.get_open() {
        return;
    }
    let old = desk.typing.get();
    let place = {
        let mut s = desk.parts.state.borrow_mut();
        let now = s.options.rotation;
        let same = old.id.and_then(|id| s.place_of(id));
        match (same, s.doc.page_info(old.page), s.seen_size(old.page)) {
            (Some((place, _)), ..) => place,
            (None, Ok(info), Ok(seen)) if now != from => {
                let size = ui.get_size();
                let right = right_to_left(&ui.get_draft(), win.get_rtl());
                let x = if right { old.right } else { old.left };
                let (x, y) = view_to_page(info, from, x, old.top + size * 0.75);
                let point = Rect {
                    x,
                    y,
                    w: 0.0,
                    h: 0.0,
                };
                let r = page_rect_to_view(info, now, point);
                place_at(old.page, seen, r.x, r.y, size)
            }
            _ => return,
        }
    };
    stand(desk, &win, place);
}

fn room(desk: &Desk, text: &str, size: f32) -> WritingRoom {
    let rtl = desk.weak.upgrade().is_some_and(|w| w.get_rtl());
    let right = right_to_left(text, rtl);
    let place = desk.typing.get();
    let state = desk.parts.state.try_borrow().ok();
    let Some(seen) = state.and_then(|s| s.seen_size(place.page).ok()) else {
        return WritingRoom {
            w: NARROWEST,
            h: size * 2.0,
            right,
        };
    };
    let (w, h) = measured(text, size, limit(place, seen.0, right));
    WritingRoom {
        w: w.max(size),
        h,
        right,
    }
}

/// Put what was typed onto the page. False when that is not possible: the field stays open then,
/// so that no words are lost.
pub(crate) fn finish(desk: &Desk, keyboard: bool) -> bool {
    let Some(win) = desk.weak.upgrade() else {
        return true;
    };
    let ui = win.global::<Writing>();
    if !ui.get_open() {
        return true;
    }
    ui.set_unwritten(false);
    let rtl = win.get_rtl();
    let mut place = desk.typing.get();
    let pages = desk.parts.state.try_borrow().map(|s| s.doc.page_count());
    if let Some(last) = pages.ok().filter(|n| *n > 0 && place.page >= *n) {
        place.page = last - 1;
        stand(desk, &win, place);
    }
    let text = typed_text(&ui.get_draft());
    let refuse = |mut problem: String| {
        if keyboard {
            problem.push_str(if rtl {
                " اضغط Esc مرة أخرى للخروج دون كتابته."
            } else {
                " Press Esc again to leave without it."
            });
            ui.set_refused(ui.get_draft());
            ui.set_unwritten(true);
        }
        win.set_error_text(problem.into());
        false
    };
    if let Some(problem) = problem(&text, rtl) {
        return refuse(problem);
    }
    let old = place
        .id
        .and_then(|id| desk.parts.state.borrow_mut().typed(id));
    let (size, color) = style(&win, old.as_ref().and_then(|(m, _)| m.color));
    let empty = text.trim().is_empty();
    let action = match (place.id, old) {
        (Some(id), Some(_)) if empty => Some(Action::Remove(id)),
        (Some(id), Some(_)) => {
            let unfit = desk.parts.state.borrow_mut().unfit(id, &text, size, rtl);
            if let Some(problem) = unfit {
                return refuse(problem);
            }
            Some(Action::Retype(id, text, size, color))
        }
        _ if empty => None,
        _ => {
            let right = right_to_left(&text, rtl);
            let seen = desk.parts.state.borrow().seen_size(place.page);
            let (wide, high) = seen.unwrap_or((NARROWEST, f32::MAX));
            let room = limit(place, wide, right);
            let (w, h) = measured(&text, size, room);
            if h > high + 0.5 {
                return refuse(if room < wide / 2.0 {
                    higher_beside_edge(rtl)
                } else {
                    higher_than_page(rtl)
                });
            }
            let to = Rect {
                x: if right { place.right - w } else { place.left },
                // Up a little when the lines would leave the page.
                y: place.top.min(high - h).max(0.0),
                w,
                h,
            };
            Some(Action::Type(place.page, to, text, size, color))
        }
    };
    // First, so that nothing here is done twice.
    ui.set_open(false);
    let done = action.is_none_or(|action| desk.request_now(action));
    if !done {
        // The words are still in the field, and nowhere else.
        ui.set_open(true);
        // Nothing was tried while another file is being opened.
        if desk.parts.installing.load(Ordering::SeqCst) {
            return false;
        }
        return refuse(win.get_error_text().into());
    }
    ui.set_draft("".into());
    if keyboard && win.global::<Signing>().get_placed() {
        win.global::<Signing>().set_grab(true);
    }
    true
}

/// [`finish`] before the file is saved or left. Shows the field when it has to stay open.
pub(crate) fn settle(desk: &Desk) -> bool {
    let done = finish(desk, false);
    if let (false, Some(win)) = (done, desk.weak.upgrade()) {
        let place = desk.typing.get();
        win.invoke_jump(place.page as i32, place.top);
    }
    done
}

/// Give the selected text the size and colour chosen in the bar.
fn restyle(desk: &Desk) {
    let Some(win) = desk.weak.upgrade() else {
        return;
    };
    if win.global::<Writing>().get_open() {
        return;
    }
    let old = {
        let mut s = desk.parts.state.borrow_mut();
        let id = s.selected_comment();
        id.and_then(|id| s.typed(id))
    };
    if let Some((mark, _)) = old {
        let (size, color) = style(&win, mark.color);
        let mut s = desk.parts.state.borrow_mut();
        if let Some(problem) = s.unfit(mark.id, &mark.text, size, win.get_rtl()) {
            win.set_error_text(problem.into());
            // The bar shows the size it has.
            sync(&win, &s);
            return;
        }
        drop(s);
        desk.request(Action::Retype(mark.id, mark.text, size, color));
    }
}

/// How wide a line may get in the view.
fn limit(place: Place, wide: f32, right: bool) -> f32 {
    let room = if right {
        place.right
    } else {
        wide - place.left
    };
    place.width.unwrap_or(room).max(NARROWEST)
}

pub(crate) fn bind(win: &ViewerWindow, desk: &Rc<Desk>) {
    let ui = win.global::<Writing>();
    ui.set_open(false);
    ui.set_draft("".into());
    let d = Rc::clone(desk);
    ui.on_begin(move |page, x, y| {
        d.request(Action::Write(page.max(0) as usize, x, y));
    });
    let d = Rc::clone(desk);
    ui.on_edit(move || {
        let id = d.parts.state.borrow().selected_comment();
        if let Some(id) = id {
            d.request(Action::Rewrite(id));
        }
    });
    let d = Rc::clone(desk);
    ui.on_room(move |text, size| room(&d, &text, size));
    let d = Rc::clone(desk);
    ui.on_finish(move |keyboard| {
        finish(&d, keyboard);
    });
    let d = Rc::clone(desk);
    ui.on_restyle(move || restyle(&d));
    let d = Rc::clone(desk);
    ui.on_leave(move || {
        if let Some(win) = d.weak.upgrade() {
            let ui = win.global::<Writing>();
            ui.set_open(false);
            ui.set_draft("".into());
            win.set_error_text("".into());
            // The bar shows the size and colour the text on the page still has.
            sync(&win, &d.parts.state.borrow());
        }
    });
    let d = Rc::clone(desk);
    ui.on_turned(move |from| turned(&d, from.max(0) as u16));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use wathaeq_core::fonts_read;

    #[test]
    fn a_letter_the_font_lacks_does_not_slow_typing_down() {
        let text = "كلمة عربية ".repeat(300) + "\u{FDFA}";
        let none = fonts_read();
        assert_eq!(untypable_letters("a\u{FDFA}b\u{FDFA}漢").unwrap().len(), 2);
        let before = fonts_read();
        assert!(before - none <= 1);
        let start = Instant::now();
        let (w, h) = measured(&text, 14.0, 400.0);
        assert!(w > 300.0 && w <= 400.2 && h > 500.0, "{w} {h}");
        // The next key.
        measured(&(text + "ا"), 14.0, 400.0);
        assert_eq!(fonts_read(), before, "the font was read again");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn what_cannot_be_typed_is_named() {
        assert_eq!(problem("plain, وعربي", false), None);
        assert!(problem("a 漢", false).unwrap().contains("“漢”"));
        for (hidden, code) in [('\u{FFFA}', "U+FFFA"), ('\u{E123}', "U+E123")] {
            for rtl in [true, false] {
                let said = problem(&format!("a{hidden}"), rtl).unwrap();
                assert!(said.contains(code), "{said}");
            }
        }
        // A paste brings these for a new line.
        let pasted = typed_text("one\u{2028}two\u{2029}three\r\nfour");
        assert_eq!(pasted, "one\ntwo\nthree\nfour");
        assert_eq!(problem(&pasted, false), None);
        let long = "ab ".repeat(MAX_MARK_TEXT / 3 + 1);
        assert!(problem(&long, false).unwrap().contains("32000"));
        assert_eq!(problem(&long[..MAX_MARK_TEXT], false), None);
    }
}
