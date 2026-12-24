// SPDX-License-Identifier: MPL-2.0
//! Text typed straight onto a page through the window.

use super::{
    markup::{pdf_date, Action, Desk},
    sign::upright,
    view_to_page, Session, Signing, Writing, WritingRoom, ViewerWindow,
};
use slint::{Color, ComponentHandle, Model};
use std::rc::Rc;
use wathaeq_core::{measure_text, untypable_letter, Mark, MarkId, Quad, Rect, Result, TEXT_SIZES};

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
    let measure = |text: &str| measure_text(text, size, Some(limit));
    measure(text)
        .or_else(|_| {
            let plain: String = text
                .chars()
                .map(|c| match untypable_letter(&c.to_string()) {
                    Ok(None) => c,
                    _ => 'n',
                })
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
        let quad = old.quads[0];
        let wide = width_of(&quad);
        let limit = if is_broken(&old, was, wide) {
            wide * (size / was)
        } else {
            f32::INFINITY
        };
        let right = right_to_left(text, false);
        let (a, b, below) = ((quad[0], quad[1]), (quad[2], quad[3]), (quad[4], quad[5]));
        let (from, to) = if right { (b, a) } else { (a, b) };
        let room = self.room_towards(old.page, from, to).max(wide);
        let (w, h) = measured(text, size, limit.min(room));
        let mut quad = resized(quad, w, right);
        // Up a little when more lines would leave the page.
        let over = (h - self.room_towards(old.page, a, below)).min(
            self.room_towards(old.page, below, a) - (a.0 - below.0).hypot(a.1 - below.1) as f32,
        );
        if over > 0.0 {
            let high = (below.0 - a.0).hypot(below.1 - a.1).max(0.01);
            let part = f64::from(over) / high;
            for point in quad.as_chunks_mut::<2>().0 {
                point[0] -= (below.0 - a.0) * part;
                point[1] -= (below.1 - a.1) * part;
            }
        }
        self.edit
            .change_text(id, quad, text, size, color, &pdf_date())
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

/// Said when the font of typed text lacks a letter. `None` when all can be typed.
pub(crate) fn missing(text: &str, rtl: bool) -> Option<String> {
    let letter = untypable_letter(text).ok().flatten()?;
    Some(if rtl {
        format!("لا يتضمن خط هذه الأداة الحرف «{letter}». احذفه أو اكتب غيره.")
    } else {
        format!(
            "The font for typed text doesn't have “{letter}”. Take it out or write something else."
        )
    })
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
    let (left, right) = if x < 0.0 {
        (wide * 0.12, wide * 0.88)
    } else {
        (x.min(wide - NARROWEST).max(0.0), x.max(NARROWEST).min(wide))
    };
    let size = ui.get_size();
    let place = Place {
        page,
        id: None,
        left,
        right,
        // The letters stand where the click was, not below it.
        top: (y - size * 0.75).clamp(0.0, (high - size * 1.5).max(0.0)),
        width: None,
    };
    open(desk, win, place, "");
}

/// Open the field in the place of the selected text.
pub(crate) fn edit(desk: &Desk, win: &ViewerWindow, id: MarkId) {
    if win.global::<Writing>().get_open() {
        return;
    }
    let found = {
        let mut s = desk.parts.state.borrow_mut();
        s.typed(id).and_then(|(mark, size)| {
            let r = *s.view_rects(&mark).first()?;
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
        })
    };
    if let Some((place, text)) = found {
        open(desk, win, place, &text);
    }
}

fn open(desk: &Desk, win: &ViewerWindow, place: Place, text: &str) {
    let ui = win.global::<Writing>();
    desk.typing.set(place);
    ui.set_page(place.page as i32);
    ui.set_left(place.left);
    ui.set_right(place.right);
    ui.set_top(place.top);
    ui.set_draft(text.into());
    ui.set_open(true);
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
    let text = ui.get_draft().to_string();
    if let Some(problem) = missing(&text, win.get_rtl()) {
        win.set_error_text(problem.into());
        return false;
    }
    let place = desk.typing.get();
    let old = place
        .id
        .and_then(|id| desk.parts.state.borrow_mut().typed(id));
    let (size, color) = style(&win, old.as_ref().and_then(|(m, _)| m.color));
    let empty = text.trim().is_empty();
    let action = match (place.id, old) {
        (Some(id), Some(_)) if empty => Some(Action::Remove(id)),
        (Some(id), Some(_)) => Some(Action::Retype(id, text, size, color)),
        _ if empty => None,
        _ => {
            let right = right_to_left(&text, win.get_rtl());
            let seen = desk.parts.state.borrow().seen_size(place.page);
            let (wide, high) = seen.unwrap_or((NARROWEST, f32::MAX));
            let (w, h) = measured(&text, size, limit(place, wide, right));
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
    ui.set_draft("".into());
    let done = action.is_none_or(|action| desk.request_now(action));
    if keyboard && win.global::<Signing>().get_placed() {
        win.global::<Signing>().set_grab(true);
    }
    done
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
}
