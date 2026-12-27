// SPDX-License-Identifier: MPL-2.0
//! Signing with a picture: the panel where it is drawn, typed or chosen, keeping it for next
//! time when asked to, and where it lies on the page.

use super::aside::Signature;
use super::markup::{pdf_date, Action, Desk};
use super::{MarkBox, Session, Signing, ViewerWindow};
use slint::{Color, ComponentHandle, Image, Model, Rgba8Pixel, SharedPixelBuffer};
use std::cell::{Cell, RefCell};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{atomic::AtomicBool, Arc, LazyLock};
use wathaeq_core::{
    stroke_commands, writer::write_atomic, Document, EditNotice, Error, Limits, MarkId, Quad, Rect,
    Result, SignPicture,
};
use wathaeq_render::{render_checked, RenderOptions};

/// Largest size of a new signature, in points.
const WIDEST: f32 = 180.0;
const TALLEST: f32 = 72.0;
/// Pen width on the pad.
const PEN: f32 = 2.4;
/// Points closer than this to the last one are not kept.
const APART: f32 = 1.2;
/// Largest picture file.
const MAX_PICTURE: u64 = 40 * 1024 * 1024;
/// Largest side of the picture shown in the panel.
const PREVIEW: f32 = 720.0;

/// Writes typed signatures. It has Arabic and Latin letters.
static HAND: LazyLock<Arc<[u8]>> =
    LazyLock::new(|| Arc::from(&include_bytes!("../assets/fonts/ArefRuqaa-Regular.ttf")[..]));

impl Session {
    /// Put a signature on `page`, in the middle, around this height of the turned view.
    pub fn place_signature(
        &mut self,
        page: usize,
        art: Arc<SignPicture>,
        y: f32,
        author: &str,
    ) -> Result<MarkId> {
        let info = self.doc.page_info(page)?;
        let (w, h) = art.size()?;
        if !(w > 0.0 && h > 0.0) {
            return Err(Error::InvalidPdf("the signature is empty".into()));
        }
        // The page as it is seen, whichever way it is turned.
        let turned = !self.options.rotation.is_multiple_of(180);
        let (across, down) = if turned {
            (info.height, info.width)
        } else {
            (info.width, info.height)
        };
        let fit = (WIDEST.min(across * 0.6) / w).min(TALLEST.min(down * 0.4) / h);
        let (w, h) = (w * fit, h * fit);
        let (w, h) = if turned { (h, w) } else { (w, h) };
        let (x, y) = super::view_to_page(info, self.options.rotation, across / 2.0, y);
        let rect = Rect {
            x: (x - w / 2.0).clamp(0.0, (info.width - w).max(0.0)),
            y: (y - h / 2.0).clamp(0.0, (info.height - h).max(0.0)),
            w,
            h,
        };
        let quad = upright(self.doc.display_quad(page, rect)?, self.options.rotation);
        let id = self
            .edit
            .add_signature(page, quad, art, author.trim(), &pdf_date())?;
        self.select_comment(Some(id));
        Ok(id)
    }

    /// Move a signature or typed text to a box of the turned view.
    pub fn move_signature(&mut self, id: MarkId, to: Rect) -> Result<bool> {
        let Some((page, typed)) = self
            .comments()
            .iter()
            .find(|m| m.id == id)
            .map(|m| (m.page, m.size.is_some()))
        else {
            return Ok(false);
        };
        if typed {
            return self.move_text(id, to);
        }
        let rect = self.page_rect(page, (to.x, to.y), (to.x + to.w, to.y + to.h))?;
        if rect.w < 1.0 || rect.h < 1.0 {
            return Ok(false);
        }
        let quad = self.doc.display_quad(page, rect)?;
        self.edit.move_mark(id, quad, &pdf_date())
    }

    /// Page and box in the turned view of the selected comment, when it can be moved.
    pub fn selected_signature(&self) -> Option<(usize, Rect)> {
        let mark = self.selected_mark()?;
        if !mark.can_move {
            return None;
        }
        Some((mark.page, *self.view_rects(mark).first()?))
    }
}

/// The corners of a box in the order in which they are seen when the view is turned.
pub(crate) fn upright(corners: Quad, rotation: u16) -> Quad {
    let order = match rotation % 360 {
        90 => [2, 0, 3, 1],
        180 => [3, 2, 1, 0],
        270 => [1, 3, 0, 2],
        _ => [0, 1, 2, 3],
    };
    let mut quad = corners;
    for (to, from) in order.into_iter().enumerate() {
        quad[to * 2] = corners[from * 2];
        quad[to * 2 + 1] = corners[from * 2 + 1];
    }
    quad
}

/// Show where the selected signature or typed text lies.
pub(crate) fn sync(win: &ViewerWindow, session: &Session) {
    let ui = win.global::<Signing>();
    match session.selected_signature() {
        Some((page, r)) => {
            if let Some(mark) = session.selected_mark() {
                ui.set_frame_kind(super::markup::kind_id(mark.kind));
            }
            ui.set_page(page as i32);
            ui.set_box(MarkBox {
                x: r.x,
                y: r.y,
                w: r.w,
                h: r.h,
            });
            ui.set_placed(true);
        }
        None => ui.set_placed(false),
    }
}

/// Why a signature cannot be put in this file.
pub(crate) fn refusal(notice: EditNotice, rtl: bool) -> &'static str {
    match (notice, rtl) {
        (EditNotice::Restricted, false) => "The owner of this file doesn't allow adding to it.",
        (EditNotice::Restricted, true) => "صاحب هذا الملف لا يسمح بالإضافة إليه.",
        (EditNotice::Truncated, false) => {
            "Only part of this file is open, so it can't be changed safely."
        }
        (EditNotice::Truncated, true) => "لم يُفتح إلا جزء من هذا الملف، لذلك لا يمكن تغييره بأمان.",
        (_, false) => {
            "This file is protected. A signature can't be added without removing its protection."
        }
        (_, true) => "هذا الملف محمي. لا يمكن إضافة توقيع دون إزالة حمايته.",
    }
}

/// What a signature picture does to a file its author certified, when that differs from what
/// a comment does.
pub(crate) fn warning(notice: EditNotice, rtl: bool) -> Option<&'static str> {
    match (notice, rtl) {
        (EditNotice::Certified(2), false) => Some(
            "The author certified this file and allows only filling in and certificate signatures. A picture makes the certification invalid.",
        ),
        (EditNotice::Certified(2), true) => Some(
            "اعتمد صاحب الملف هذه النسخة ولا يسمح إلا بالتعبئة والتوقيع بشهادة رقمية. إضافة صورة تُبطل الاعتماد.",
        ),
        _ => None,
    }
}

pub(crate) fn failure(err: &Error, rtl: bool) -> String {
    match err {
        Error::EncryptionUnsupported(_) => refusal(EditNotice::Protected, rtl).to_string(),
        _ if rtl => "تعذّر وضع التوقيع في هذا الملف.".to_string(),
        _ => format!("The signature couldn't be put in this file ({err})."),
    }
}

pub(crate) fn read_bounded(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_PICTURE + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PICTURE {
        return Err(std::io::Error::other("the file is too large"));
    }
    Ok(bytes)
}

/// Write the whole file or nothing, for this person only.
fn keep(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    write_atomic(path, bytes)?;
    #[cfg(unix)]
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(())
}

/// The picture as it will look on the page, for the panel.
fn preview(art: &SignPicture) -> Option<Image> {
    let limits = Limits::attachment();
    let doc = Document::open(art.page(limits).ok()?, limits).ok()?;
    let info = doc.page_info(0).ok()?;
    let options = RenderOptions {
        transparent_bg: true,
        ..RenderOptions::default()
    };
    let scale = PREVIEW / info.width.max(info.height).max(1.0);
    let drawn = render_checked(&doc, 0, scale, options, &AtomicBool::new(false))
        .ok()
        .filter(|d| !d.partial)?;
    let shown =
        SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&drawn.rgba, drawn.width, drawn.height);
    Some(Image::from_rgba8(shown))
}

/// Keep the signature that was just placed, when that was asked for.
pub(crate) fn store(win: &ViewerWindow, art: &SignPicture) {
    let ui = win.global::<Signing>();
    let path = ui.get_keep_file();
    if !ui.get_keep() || path.is_empty() {
        return;
    }
    if keep(Path::new(path.as_str()), &art.to_bytes()).is_err() {
        win.set_error_text(
            if win.get_rtl() {
                "أُضيف التوقيع إلى الصفحة، لكن تعذّر حفظه على هذا الجهاز."
            } else {
                "The signature is on the page, but it couldn't be kept on this computer."
            }
            .into(),
        );
    }
}

/// The panel's own state.
struct Signer {
    desk: Rc<Desk>,
    strokes: RefCell<Vec<Vec<(f32, f32)>>>,
    picture: RefCell<Option<Arc<SignPicture>>>,
    /// The kept signature was read, or there is none.
    looked: Cell<bool>,
}

impl Signer {
    fn window(&self) -> Option<ViewerWindow> {
        self.desk.weak.upgrade()
    }

    fn say(&self, en: &str, ar: &str) {
        if let Some(win) = self.window() {
            let text = if win.get_rtl() { ar } else { en };
            win.global::<Signing>().set_problem(text.into());
        }
    }

    fn keep_file(&self) -> Option<PathBuf> {
        let path = self.window()?.global::<Signing>().get_keep_file();
        (!path.is_empty()).then(|| PathBuf::from(path.as_str()))
    }

    fn show(&self, art: SignPicture) {
        let Some(win) = self.window() else { return };
        let ui = win.global::<Signing>();
        let ink = |ink: [u8; 3]| {
            let at = ui
                .get_inks()
                .iter()
                .position(|c| [c.red(), c.green(), c.blue()] == ink);
            at.unwrap_or(0) as i32
        };
        match art {
            SignPicture::Drawn {
                strokes, ink: c, ..
            } => {
                ui.set_ink(ink(c));
                ui.set_strokes(stroke_commands(&strokes).into());
                *self.strokes.borrow_mut() = strokes;
                ui.set_mode(0);
            }
            SignPicture::Typed { text, ink: c, .. } => {
                ui.set_ink(ink(c));
                ui.set_typed(text.into());
                ui.set_mode(1);
            }
            art @ SignPicture::Image { .. } => {
                let Some(shown) = preview(&art) else {
                    self.unusable();
                    return;
                };
                ui.set_picture(shown);
                ui.set_has_picture(true);
                *self.picture.borrow_mut() = Some(Arc::new(art));
                ui.set_mode(2);
            }
        }
    }

    /// Bring back the signature kept from last time.
    fn recall(&self) {
        if self.looked.replace(true) {
            return;
        }
        let (Some(win), Some(path)) = (self.window(), self.keep_file()) else {
            return;
        };
        let bytes = match read_bounded(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => Vec::new(),
        };
        // Ticked, so that unticking removes the file even when it cannot be read.
        win.global::<Signing>().set_keep(true);
        match SignPicture::from_bytes(&bytes, &HAND, Limits::attachment()) {
            Ok(art) => self.show(art),
            Err(_) => self.say(
                "The signature kept on this computer can't be read.",
                "تعذّرت قراءة التوقيع المحفوظ على هذا الجهاز.",
            ),
        }
    }

    fn start(&self) {
        let Some(win) = self.window() else { return };
        let notice = self.desk.parts.state.borrow().edit.comment_notice();
        if notice.is_refusal() {
            win.set_error_text(refusal(notice, win.get_rtl()).into());
            return;
        }
        let ui = win.global::<Signing>();
        ui.set_problem("".into());
        self.recall();
        win.global::<super::Protecting>().invoke_close();
        ui.set_touched(false);
        ui.set_open(true);
    }

    /// Keep what waits with its file, and leave none of it for the next one.
    fn set_aside(&self) {
        let Some(win) = self.window() else { return };
        let ui = win.global::<Signing>();
        if !ui.get_waits() {
            return;
        }
        let kept = Signature {
            strokes: self.strokes.take(),
            typed: ui.get_typed(),
            picture: self.picture.take(),
            mode: ui.get_mode(),
            ink: ui.get_ink(),
            keep: ui.get_keep(),
        };
        self.desk.parts.state.borrow_mut().aside.signature = Some(kept);
        ui.set_typed("".into());
        ui.set_touched(false);
        ui.set_open(false);
    }

    fn bring_back(&self) {
        if self.desk.parts.state.borrow().aside.signature.is_none() {
            return;
        }
        self.start();
        let Some(win) = self.window() else { return };
        let ui = win.global::<Signing>();
        if !ui.get_open() {
            // It stays aside, and is still asked about.
            return;
        }
        let kept = self.desk.parts.state.borrow_mut().aside.signature.take();
        let Some(kept) = kept else { return };
        ui.set_problem("".into());
        ui.set_strokes(stroke_commands(&kept.strokes).into());
        *self.strokes.borrow_mut() = kept.strokes;
        let shown = kept.picture.as_deref().and_then(preview);
        ui.set_has_picture(shown.is_some());
        ui.set_picture(shown.unwrap_or_default());
        *self.picture.borrow_mut() = kept.picture;
        ui.set_typed(kept.typed);
        ui.set_mode(kept.mode);
        ui.set_ink(kept.ink);
        ui.set_keep(kept.keep);
        ui.set_touched(true);
    }

    fn pen(&self, step: i32, x: f32, y: f32) {
        let Some(win) = self.window() else { return };
        let mut strokes = self.strokes.borrow_mut();
        if step == 0 {
            strokes.push(vec![(x, y)]);
        } else if let Some(stroke) = strokes.last_mut() {
            let far = stroke
                .last()
                .is_none_or(|(a, b)| (x - a).hypot(y - b) >= APART);
            if !far {
                return;
            }
            stroke.push((x, y));
        }
        let ui = win.global::<Signing>();
        ui.set_problem("".into());
        ui.set_touched(true);
        ui.set_strokes(stroke_commands(&strokes).into());
    }

    fn clear(&self) {
        let Some(win) = self.window() else { return };
        let ui = win.global::<Signing>();
        ui.set_problem("".into());
        match ui.get_mode() {
            0 => {
                self.strokes.borrow_mut().clear();
                ui.set_strokes("".into());
            }
            1 => ui.set_typed("".into()),
            _ => {
                *self.picture.borrow_mut() = None;
                ui.set_has_picture(false);
                ui.set_picture(Image::default());
            }
        }
    }

    fn choose(&self, path: &Path) {
        let art = read_bounded(path)
            .ok()
            .and_then(|bytes| SignPicture::image(bytes, Limits::attachment()).ok());
        match art {
            Some(art) => {
                self.say("", "");
                self.show(art);
                if let Some(win) = self.window() {
                    win.global::<Signing>().set_touched(true);
                }
            }
            None => self.unusable(),
        }
    }

    fn unusable(&self) {
        self.say(
            "This picture can't be used. Choose a PNG, JPEG, WebP or TIFF file.",
            "تعذّر استخدام هذه الصورة. اختر ملف PNG أو JPEG أو WebP أو TIFF.",
        );
    }

    /// The signature as the panel shows it.
    fn made(&self) -> Option<Arc<SignPicture>> {
        let win = self.window()?;
        let ui = win.global::<Signing>();
        let ink = ui
            .get_inks()
            .row_data(ui.get_ink().max(0) as usize)
            .unwrap_or(Color::from_rgb_u8(0, 0, 0));
        let ink = [ink.red(), ink.green(), ink.blue()];
        let made = match ui.get_mode() {
            0 => SignPicture::Drawn {
                strokes: self.strokes.borrow().clone(),
                width: PEN,
                ink,
            },
            1 => SignPicture::Typed {
                text: ui.get_typed().into(),
                font: Arc::clone(&HAND),
                ink,
            },
            _ => return self.picture.borrow().clone(),
        };
        let missing = made.missing_letter();
        match made.checked() {
            Ok(art) => Some(Arc::new(art)),
            Err(_) => {
                match missing {
                    Some(letter) => self.say(
                        &format!("The handwriting font doesn't have the letter “{letter}”. Draw the signature instead."),
                        &format!("لا يتضمن خط الكتابة اليدوية الحرف «{letter}». ارسم التوقيع بدلًا من كتابته."),
                    ),
                    None => self.say(
                        "This signature can't be written. Draw it instead.",
                        "تعذّرت كتابة هذا التوقيع. ارسمه بدلًا من ذلك.",
                    ),
                }
                None
            }
        }
    }

    fn add(&self, page: usize, y: f32) {
        let Some(art) = self.made() else { return };
        self.desk.request(Action::Sign(art, page, y));
    }

    fn keep_changed(&self, on: bool) {
        let Some(path) = self.keep_file().filter(|_| !on) else {
            return;
        };
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                if let Some(win) = self.window() {
                    win.global::<Signing>().set_keep(true);
                }
                self.say(
                    "The signature couldn't be removed from this computer.",
                    "تعذّرت إزالة التوقيع من هذا الجهاز.",
                );
            }
            _ => self.say("", ""),
        }
    }
}

/// Wire the signature panel and the frame of `win` to its session.
pub(crate) fn bind(win: &ViewerWindow, desk: &Rc<Desk>) {
    let signer = Rc::new(Signer {
        desk: Rc::clone(desk),
        strokes: RefCell::default(),
        picture: RefCell::default(),
        looked: Cell::new(false),
    });
    let ui = win.global::<Signing>();
    // Drawn, typed or chosen for the last file. The next one must not show whose name it was.
    ui.set_strokes("".into());
    ui.set_typed("".into());
    ui.set_has_picture(false);
    ui.set_picture(Image::default());
    let s = Rc::clone(&signer);
    ui.on_start(move || s.start());
    let s = Rc::clone(&signer);
    ui.on_set_aside(move || s.set_aside());
    let s = Rc::clone(&signer);
    ui.on_bring_back(move || s.bring_back());
    let s = Rc::clone(&signer);
    ui.on_pen(move |step, x, y| s.pen(step, x, y));
    let s = Rc::clone(&signer);
    ui.on_clear(move || s.clear());
    let s = Rc::clone(&signer);
    ui.on_picture_chosen(move |path| s.choose(Path::new(path.as_str())));
    let s = Rc::clone(&signer);
    ui.on_keep_changed(move |on| s.keep_changed(on));
    let s = Rc::clone(&signer);
    ui.on_add(move |page, y| s.add(page.max(0) as usize, y));
    let d = Rc::clone(desk);
    ui.on_move(move |x, y, w, h| {
        let id = d.parts.state.borrow().selected_comment();
        if let Some(id) = id {
            d.request(Action::Move(id, Rect { x, y, w, h }));
        }
    });
    let d = Rc::clone(desk);
    ui.on_remove(move || {
        let id = d.parts.state.borrow().selected_comment();
        if let Some(id) = id {
            d.request(Action::Remove(id));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kept_signature_is_replaced_whole_and_comes_back() {
        let folder = std::env::temp_dir().join(format!("wathaeq-keep-{}", std::process::id()));
        let path = folder.join("deeper").join("signature");
        let art = |text: &str| SignPicture::Typed {
            text: text.into(),
            font: Arc::clone(&HAND),
            ink: [1, 2, 3],
        };
        for name in ["Sara", "سارة"] {
            keep(&path, &art(name).to_bytes()).unwrap();
            let read =
                SignPicture::from_bytes(&read_bounded(&path).unwrap(), &HAND, Limits::attachment());
            assert!(read.unwrap() == art(name));
        }
        // Nothing half written is left beside it.
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
        std::fs::remove_dir_all(folder).unwrap();
    }
}
