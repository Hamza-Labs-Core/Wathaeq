// SPDX-License-Identifier: MPL-2.0
//! Signing with a picture through the real window: drawing, typing, choosing, keeping, moving.
mod common;

use common::{click, find, key, on_ui_thread, picture, sample_form, settle, tap, type_text};
use slint::{
    platform::{Key, PointerEventButton, WindowEvent},
    ComponentHandle, LogicalPosition, SharedString,
};
use std::path::PathBuf;
use wathaeq_core::{EditSession, Limits, Mark, MarkKind};
use wathaeq_slint::{Markup, Signing, ViewerWindow};

fn agreement(rtl: bool) -> Vec<u8> {
    let lang = if rtl { "ar" } else { "en" };
    std::fs::read(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../docs/samples/agreement-{lang}.pdf")),
    )
    .unwrap()
}

fn open(rtl: bool) -> (ViewerWindow, common::Saved) {
    let title = if rtl { "عقد.pdf" } else { "Agreement.pdf" };
    let (ui, saved) = common::window(agreement(rtl), title, rtl);
    ui.invoke_focus_viewer();
    settle(ui.window());
    (ui, saved)
}

fn panel(ui: &ViewerWindow) -> Signing<'_> {
    let sign = ui.global::<Signing>();
    sign.invoke_start();
    settle(ui.window());
    sign
}

fn signatures(bytes: &[u8]) -> Vec<Mark> {
    let edit = EditSession::open(bytes.to_vec(), Limits::standalone()).unwrap();
    let mut marks = edit.marks().0;
    marks.retain(|m| m.kind == MarkKind::Signature);
    marks
}

fn moved(window: &slint::Window, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    window.dispatch_event(WindowEvent::PointerMoved { position });
}

fn drag(window: &slint::Window, points: &[(f32, f32)]) {
    let button = PointerEventButton::Left;
    let (x, y) = points[0];
    let position = LogicalPosition::new(x, y);
    moved(window, x, y);
    window.dispatch_event(WindowEvent::PointerPressed { position, button });
    for (x, y) in points {
        moved(window, *x, *y);
    }
    let (x, y) = points[points.len() - 1];
    let position = LogicalPosition::new(x, y);
    window.dispatch_event(WindowEvent::PointerReleased { position, button });
}

const PAD: &str = "Drawing area. To sign with the keyboard, choose Type.";
const FRAME: &str = "Signature. Arrow keys move it, plus and minus resize it, Delete removes it.";

#[test]
fn a_drawn_signature_is_placed_moved_with_keys_and_saved() {
    on_ui_thread(|| {
        let (ui, saved) = open(false);
        click(ui.window(), "Signature");
        settle(ui.window());
        let sign = ui.global::<Signing>();
        assert!(sign.get_open() && !sign.get_ready());
        assert!(find(
            ui.window(),
            "This is a picture of your signature, not a certificate signature. It doesn't prove who signed."
        )
        .is_some());
        // Nothing can be kept unless the app says where.
        assert!(find(ui.window(), "Keep it for next time, only on this computer").is_none());

        let (x, y) = find(ui.window(), PAD).unwrap();
        drag(
            ui.window(),
            &[
                (x - 60., y),
                (x, y - 25.),
                (x + 20., y + 20.),
                (x + 70., y - 5.),
            ],
        );
        assert!(sign.get_ready());
        click(ui.window(), "Clear");
        assert!(!sign.get_ready());
        drag(
            ui.window(),
            &[
                (x - 60., y),
                (x, y - 25.),
                (x + 20., y + 20.),
                (x + 70., y - 5.),
            ],
        );
        click(ui.window(), "Add to the page");
        settle(ui.window());
        assert!(!sign.get_open() && sign.get_placed() && ui.get_dirty());

        // It has the keyboard. Holding a key is one change.
        let start = sign.get_box();
        let right = SharedString::from(Key::RightArrow);
        for _ in 0..3 {
            let text = right.clone();
            ui.window().dispatch_event(WindowEvent::KeyPressed { text });
        }
        assert_eq!(sign.get_box().x, start.x);
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: right });
        settle(ui.window());
        let now = sign.get_box();
        assert!((now.x - start.x - 18.).abs() < 0.1 && (now.y - start.y).abs() < 0.1);
        key(ui.window(), "+");
        settle(ui.window());
        let big = sign.get_box();
        assert!(big.w > now.w && (big.h / big.w - now.h / now.w).abs() < 0.01);
        ui.invoke_organize_undo();
        assert!((sign.get_box().w - now.w).abs() < 0.1);
        ui.invoke_organize_undo();
        assert!((sign.get_box().x - start.x).abs() < 0.1);
        ui.invoke_organize_redo();

        ui.invoke_organize_save(false, false);
        let files = saved.borrow();
        assert!(files[0].starts_with(&agreement(false)));
        assert_eq!(signatures(&files[0]).len(), 1);
        drop(files);

        key(ui.window(), Key::Delete);
        settle(ui.window());
        assert!(!sign.get_placed());
        ui.invoke_organize_save(false, false);
        assert!(signatures(&saved.borrow()[1]).is_empty());
        let _ = ui.hide();
    });
}

#[test]
fn a_signature_is_dragged_and_resized_with_the_pointer() {
    on_ui_thread(|| {
        let (ui, _) = open(false);
        let sign = panel(&ui);
        click(ui.window(), "Type");
        settle(ui.window());
        type_text(ui.window(), "Sara Haddad");
        assert_eq!(sign.get_typed(), "Sara Haddad");
        key(ui.window(), Key::Return);
        settle(ui.window());
        let start = sign.get_box();
        let (x, y) = find(ui.window(), FRAME).unwrap();
        drag(
            ui.window(),
            &[(x, y), (x + 40., y + 10.), (x + 80., y + 30.)],
        );
        settle(ui.window());
        let now = sign.get_box();
        assert!(now.x > start.x && now.y > start.y && (now.w - start.w).abs() < 0.1);
        // The sheet is drawn at one scale both ways.
        let scale = 80. / (now.x - start.x);
        assert!((30. / (now.y - start.y) - scale).abs() < 0.05);

        // Pull the last corner in: the first one stays.
        let (x, y) = find(ui.window(), FRAME).unwrap();
        let corner = (x + now.w * scale / 2., y + now.h * scale / 2.);
        drag(ui.window(), &[corner, (corner.0 - 40., corner.1 - 40.)]);
        settle(ui.window());
        let small = sign.get_box();
        assert!(small.w < now.w && (small.h / small.w - now.h / now.w).abs() < 0.01);
        assert!((small.x - now.x).abs() < 0.1 && (small.y - now.y).abs() < 0.1);

        // It never leaves the page.
        drag(
            ui.window(),
            &[find(ui.window(), FRAME).unwrap(), (4000., 4000.)],
        );
        settle(ui.window());
        let end = sign.get_box();
        assert!((end.w - small.w).abs() < 0.1);

        // Esc lets go of it, a click takes it up again.
        let at = find(ui.window(), FRAME);
        key(ui.window(), Key::Escape);
        settle(ui.window());
        assert!(!sign.get_placed());
        if let Some(at) = at {
            tap(ui.window(), at);
            settle(ui.window());
            assert!(sign.get_placed());
        }
        let _ = ui.hide();
    });
}

#[test]
fn a_signature_is_kept_only_when_asked() {
    on_ui_thread(|| {
        let folder = std::env::temp_dir().join(format!("wathaeq-sign-{}", std::process::id()));
        let file = folder.join("signature");
        let place = SharedString::from(file.to_str().unwrap());

        let (ui, _) = open(true);
        ui.global::<Signing>().set_keep_file(place.clone());
        let sign = panel(&ui);
        assert!(!sign.get_keep());
        sign.set_mode(1);
        sign.set_typed("سارة حدّاد".into());
        sign.invoke_add(0, 300.);
        assert!(sign.get_placed() && !file.exists());

        let sign = panel(&ui);
        click(ui.window(), "احتفظ به للمرة القادمة على هذا الجهاز فقط");
        assert!(sign.get_keep() && !file.exists());
        sign.invoke_add(0, 400.);
        assert!(file.exists());
        let _ = ui.hide();

        // Another window finds it, and forgets it when told to.
        let (ui, _) = open(true);
        ui.global::<Signing>().set_keep_file(place);
        let sign = panel(&ui);
        assert_eq!((sign.get_mode(), sign.get_keep()), (1, true));
        assert_eq!(sign.get_typed(), "سارة حدّاد");
        click(ui.window(), "احتفظ به للمرة القادمة على هذا الجهاز فقط");
        assert!(!file.exists());
        let _ = ui.hide();
        std::fs::remove_dir_all(folder).unwrap();
    });
}

#[test]
fn what_cannot_be_used_is_explained() {
    on_ui_thread(|| {
        let (ui, _) = open(false);
        let sign = panel(&ui);
        // Letters the handwriting font does not have.
        sign.set_mode(1);
        sign.set_typed("署名".into());
        sign.invoke_add(0, 300.);
        assert!(sign.get_problem().contains("doesn't have the letter “署”"));
        assert!(sign.get_open() && !ui.get_dirty());

        let folder = std::env::temp_dir().join(format!("wathaeq-pick-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("sign.png");
        std::fs::write(&file, b"not a picture").unwrap();
        let path = SharedString::from(file.to_str().unwrap());
        sign.invoke_picture_chosen(path.clone());
        assert!(sign.get_problem().contains("can't be used") && !sign.get_has_picture());
        let dots = [[20, 30, 90, 255], [0, 0, 0, 0]].concat().repeat(60);
        std::fs::write(&file, wathaeq_core::encode_png(12, 10, &dots).unwrap()).unwrap();
        sign.invoke_picture_chosen(path);
        assert_eq!((sign.get_mode(), sign.get_problem().as_str()), (2, ""));
        assert!(sign.get_ready());
        sign.invoke_add(0, 300.);
        assert!(sign.get_placed());
        let _ = ui.hide();
        std::fs::remove_dir_all(folder).unwrap();

        // A certified file says first what a picture breaks.
        let (ui, _) = common::window(sample_form::bytes(false, 2), "Certified.pdf", false);
        let kept = std::env::temp_dir().join(format!("wathaeq-cancel-{}", std::process::id()));
        ui.global::<Signing>()
            .set_keep_file(kept.to_str().unwrap().into());
        let sign = panel(&ui);
        sign.set_keep(true);
        sign.set_mode(1);
        sign.set_typed("Sara".into());
        sign.invoke_add(0, 300.);
        let marks = ui.global::<Markup>();
        assert!(marks
            .get_question()
            .contains("A picture makes the certification invalid"));
        marks.invoke_answer(0);
        assert!(!ui.get_dirty() && sign.get_open());
        assert!(!kept.exists(), "Cancel keeps nothing");
        sign.invoke_add(0, 300.);
        marks.invoke_answer(1);
        assert!(ui.get_dirty() && !sign.get_open());
        std::fs::remove_file(kept).unwrap();
        let _ = ui.hide();
    });
}

#[test]
fn a_clear_picture_is_shown_and_stands_upright_in_a_turned_view() {
    on_ui_thread(|| {
        let folder = std::env::temp_dir().join(format!("wathaeq-clear-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("sign.png");
        // Black ink on nothing, as phones and other apps save it.
        let (w, h) = (900u32, 300u32);
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for x in 0..w {
            rgba[((h / 2 * w + x) * 4 + 3) as usize] = 255;
        }
        std::fs::write(&file, wathaeq_core::encode_png(w, h, &rgba).unwrap()).unwrap();
        for turn in [0, 90, 180, 270] {
            let (ui, saved) = open(false);
            ui.set_rotation(turn);
            common::settle(ui.window());
            let sign = panel(&ui);
            sign.invoke_picture_chosen(file.to_str().unwrap().into());
            assert_eq!((sign.get_mode(), sign.get_problem().as_str()), (2, ""));
            sign.invoke_add(0, 300.);
            let seen = sign.get_box();
            assert!((seen.w / seen.h - 3.).abs() < 0.05, "{turn}: {seen:?}");
            ui.invoke_organize_save(false, false);
            let found = signatures(saved.borrow().last().unwrap());
            assert_eq!(found.len(), 1, "{turn}");
            let _ = ui.hide();
        }
        std::fs::remove_dir_all(folder).unwrap();
    });
}

/// `retina-{ar,en}-sign{,-placed}-{dark,light}.png`, made on CI beside the other pictures.
#[test]
#[ignore = "writes pictures to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    on_ui_thread(move || {
        for (lang, rtl) in [("ar", true), ("en", false)] {
            let (ui, _) = open(rtl);
            ui.global::<Signing>().set_keep_file("signature".into());
            ui.global::<Signing>().set_can_pick(true);
            let paper = ui.global::<wathaeq_slint::PageView>();
            paper.on_remember(|_| {});
            let sign = panel(&ui);
            sign.set_mode(1);
            sign.set_ink(1);
            sign.set_typed(
                if rtl {
                    "سارة حدّاد"
                } else {
                    "Sara Haddad"
                }
                .into(),
            );
            for part in ["", "-placed"] {
                for (theme, dark) in [("dark", true), ("light", false)] {
                    ui.set_dark(dark);
                    paper.set_choice(if dark { 1 } else { -1 });
                    let name = format!("retina-{lang}-sign{part}-{theme}.png");
                    picture(&ui, &dir.join(name));
                }
                sign.set_keep_file("".into());
                sign.invoke_add(0, 440.);
            }
            let _ = ui.hide();
        }
    });
}
