// SPDX-License-Identifier: MPL-2.0
//! Highlights and notes through the real window: pointer, keyboard, list, questions, saving.
mod common;

use common::{click, find};
use i_slint_core::{accessibility::AccessibleStringProperty, items::ItemRc, window::WindowInner};
use maktab_kit::update::{StagedUpdate, TransferError, UpdateConfig};
use slint::{
    platform::{Key, PointerEventButton, WindowEvent},
    ComponentHandle, LogicalPosition, LogicalSize, Model, SharedString,
};
use std::{
    cell::RefCell,
    ops::ControlFlow,
    panic::{catch_unwind, resume_unwind, AssertUnwindSafe},
    path::PathBuf,
    rc::Rc,
    sync::{atomic::AtomicBool, mpsc, Arc, OnceLock},
    time::{Duration, Instant},
};
use wathaeq_core::{encode_png, Limits, MarkKind};
use wathaeq_slint::{
    update::{parse_release_public_key, UpdateBackend, RELEASE_PUB_HEX},
    window_editable_with_update_backend, CloseAnswer, CloseQuestion, Markup, Session, ViewerWindow,
};

type UiJob = Box<dyn FnOnce() + Send>;

/// Slint keeps its state per thread, so every test runs on the same one.
fn on_ui_thread(f: impl FnOnce() + Send + 'static) {
    static UI: OnceLock<mpsc::Sender<UiJob>> = OnceLock::new();
    let tx = UI.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<UiJob>();
        std::thread::spawn(move || {
            if std::env::var_os("WATHAEQ_SHOTS").is_some() {
                use i_slint_backend_testing::{TestingBackend, TestingBackendOptions};
                slint::platform::set_platform(Box::new(TestingBackend::new(
                    TestingBackendOptions {
                        renderer_name: Some("software".into()),
                        mock_time: false,
                        threading: true,
                    },
                )))
                .unwrap();
            } else {
                i_slint_backend_testing::init_integration_test_with_system_time();
            }
            while let Ok(job) = rx.recv() {
                job();
            }
        });
        tx
    });
    let (done, result) = mpsc::channel();
    tx.send(Box::new(move || {
        let _ = done.send(catch_unwind(AssertUnwindSafe(f)));
    }))
    .unwrap();
    if let Err(panic) = result.recv().unwrap() {
        resume_unwind(panic);
    }
}

fn pump() {
    let _ = slint::quit_event_loop();
    let _ = slint::run_event_loop();
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(20), "no {what}");
        pump();
        std::thread::sleep(Duration::from_millis(5));
    }
}

struct NoUpdates;
impl UpdateBackend for NoUpdates {
    fn check_and_stage(
        &self,
        _: &UpdateConfig,
        _: &AtomicBool,
        _: &AtomicBool,
    ) -> Result<Option<StagedUpdate>, TransferError> {
        Ok(None)
    }
}

type Saved = Rc<RefCell<Vec<Vec<u8>>>>;

fn window(bytes: Vec<u8>, title: &str, rtl: bool) -> (ViewerWindow, Saved) {
    let base = std::env::temp_dir().join(format!("wathaeq-marks-{}", std::process::id()));
    let config = UpdateConfig::with_dirs(
        "Wathaeq",
        "وثائق",
        "0.1.6",
        "https://example.invalid/release.json",
        parse_release_public_key(RELEASE_PUB_HEX).unwrap(),
        base.join("install"),
        base.join("staging"),
    );
    let saved = Saved::default();
    let sink = Rc::clone(&saved);
    let ui = window_editable_with_update_backend(
        Session::open_with_limits(bytes, Limits::attachment(), title.into()).unwrap(),
        rtl,
        None,
        move |bytes, _, _| {
            sink.borrow_mut().push(bytes);
            Ok("Saved".into())
        },
        |_, _| Ok(String::new()),
        config,
        false,
        Arc::new(NoUpdates),
    )
    .unwrap();
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(1440., 900.));
    pump();
    (ui, saved)
}

fn agreement(lang: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../docs/samples/agreement-{lang}.pdf"));
    std::fs::read(path).unwrap()
}

/// The `nth` word of at least `min` letters, with points just inside both of its ends.
fn word(bytes: &[u8], nth: usize, min: usize) -> (String, (f32, f32), (f32, f32)) {
    let session = Session::open(bytes.to_vec()).unwrap();
    let text = session.document().page_text(0).unwrap();
    let mut start = 0;
    let mut seen = 0;
    for part in text.text.split_inclusive(char::is_whitespace) {
        let word = part.trim_end();
        let end = start + word.len();
        let glyphs: Vec<_> = text
            .glyphs
            .iter()
            .filter(|g| g.byte_start >= start && g.byte_end <= end)
            .collect();
        if word.chars().count() >= min && word.chars().all(char::is_alphabetic) && glyphs.len() > 2
        {
            if seen == nth {
                let (a, b) = (glyphs[0].rect, glyphs[glyphs.len() - 1].rect);
                let y = a.y + a.h / 2.;
                let points = if a.x < b.x {
                    ((a.x + 0.1, y), (b.x + b.w - 0.1, y))
                } else {
                    ((a.x + a.w - 0.1, y), (b.x + 0.1, y))
                };
                return (word.into(), points.0, points.1);
            }
            seen += 1;
        }
        start += part.len();
    }
    panic!("no such word");
}

fn drag_word(ui: &ViewerWindow, a: (f32, f32), b: (f32, f32)) {
    ui.invoke_select(0, a.0, a.1, false);
    ui.invoke_select(0, b.0, b.1, true);
}

fn key(ui: &ViewerWindow, text: impl Into<SharedString>) {
    let text = text.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

fn with_keys(ui: &ViewerWindow, held: &[Key], text: &str) {
    for k in held {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: (*k).into() });
    }
    key(ui, text);
    for k in held {
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: (*k).into() });
    }
}

fn tap(ui: &ViewerWindow, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    for event in [
        WindowEvent::PointerMoved { position },
        WindowEvent::PointerPressed { position, button },
        WindowEvent::PointerReleased { position, button },
    ] {
        ui.window().dispatch_event(event);
    }
}

/// Middle of the lowest control with this name.
fn height_of(window: &slint::Window, label: &str) -> f32 {
    let mut lowest = 0f32;
    ItemRc::new_root(WindowInner::from_pub(window).component()).visit_descendants(|item| {
        let named = item
            .accessible_string_property(AccessibleStringProperty::Label)
            .is_some_and(|l| l == label);
        let area = item.geometry();
        if named && item.is_visible() {
            let at = item.map_to_native_window(area.origin);
            lowest = lowest.max(at.y + area.height() / 2.);
        }
        ControlFlow::<()>::Continue(())
    });
    assert!(lowest > 0., "no {label}");
    lowest
}

/// Whether the button with this name can be pressed.
fn enabled(window: &slint::Window, label: &str) -> bool {
    let root = ItemRc::new_root(WindowInner::from_pub(window).component());
    let found = root.visit_descendants(|item| {
        let property = |what| item.accessible_string_property(what);
        let named = property(AccessibleStringProperty::Label).is_some_and(|l| l == label);
        match property(AccessibleStringProperty::Enabled) {
            Some(on) if named && item.is_visible() => ControlFlow::Break(on == "true"),
            _ => ControlFlow::Continue(()),
        }
    });
    found.unwrap_or_else(|| panic!("no button labelled {label:?}"))
}

/// The sample agreements already hold a highlight and a text box from another app.
const OWN: usize = 2;

#[test]
fn a_selection_is_marked_listed_undone_and_saved_in_both_languages() {
    on_ui_thread(|| {
        for lang in ["en", "ar"] {
            let bytes = agreement(lang);
            let (ui, saved) = window(bytes.clone(), "Agreement.pdf", lang == "ar");
            let marks = ui.global::<Markup>();
            assert!(marks.get_available());
            let (text, a, b) = word(&bytes, 4, 4);
            drag_word(&ui, a, b);
            ui.invoke_focus_viewer();
            with_keys(&ui, &[Key::Control, Key::Shift], "H");
            assert_eq!(marks.get_cards().row_count(), OWN + 1, "{lang}");
            let card = marks.get_cards().row_data(OWN).unwrap();
            assert_eq!((card.kind, card.page), (1, 0));
            assert_eq!(
                card.excerpt.as_str(),
                text,
                "the word that was dragged over"
            );
            assert!(ui.get_dirty());

            ui.invoke_organize_undo();
            assert_eq!(marks.get_cards().row_count(), OWN);
            assert!(!ui.get_dirty());
            ui.invoke_organize_redo();
            assert_eq!(marks.get_cards().row_count(), OWN + 1);

            ui.invoke_organize_save(false, false);
            let out = saved.borrow().last().cloned().expect("written once");
            assert!(out.starts_with(&bytes), "the original stays at the front");
            assert!(!ui.get_dirty());
            let mut again = Session::open(out).unwrap();
            assert_eq!(again.comments().len(), OWN + 1);
            assert_eq!(again.comments()[OWN].kind, MarkKind::Highlight);
            let _ = ui.hide();
        }
    });
}

#[test]
fn a_note_is_placed_with_the_pointer_typed_recoloured_and_deleted() {
    on_ui_thread(|| {
        let (ui, saved) = window(agreement("en"), "Agreement.pdf", false);
        let marks = ui.global::<Markup>();
        marks.invoke_press(4);
        assert_eq!(marks.get_tool(), 4);
        assert!(marks.get_open());
        pump();
        tap(&ui, 640., 500.);
        assert_eq!(marks.get_cards().row_count(), OWN + 1);
        assert_eq!(marks.get_tool(), 0, "one press, one note");
        assert_eq!(marks.get_selected(), OWN as i32);
        pump();
        assert!(ui.get_inline_editor_focused(), "ready to type");
        let apart = height_of(ui.window(), "Comment text") - height_of(ui.window(), "Delete");
        // The rows with the decisions and the colours are between them.
        assert!(
            (60. ..170.).contains(&apart),
            "the editor is one block: {apart}"
        );
        for c in "Ask about مبلغ".chars() {
            key(&ui, c);
        }
        // Saving keeps what is being typed.
        with_keys(&ui, &[Key::Control], "s");
        assert_eq!(
            marks.get_cards().row_data(OWN).unwrap().text,
            "Ask about مبلغ"
        );
        let mut again = Session::open(saved.borrow().last().unwrap().clone()).unwrap();
        assert_eq!(again.comments()[OWN].text, "Ask about مبلغ");

        marks.invoke_recolor(OWN as i32, 2);
        assert_eq!(marks.get_cards().row_data(OWN).unwrap().ink_index, 2);
        marks.invoke_remove(OWN as i32);
        assert_eq!(marks.get_cards().row_count(), OWN);
        assert_eq!(marks.get_selected(), -1);
        ui.invoke_organize_undo();
        assert_eq!(marks.get_cards().row_data(OWN).unwrap().ink_index, 2);
        let _ = ui.hide();
    });
}

#[test]
fn a_comment_is_answered_and_marked_as_done() {
    for (lang, rtl, reply, add, leave, done, canceled, field) in [
        (
            "en",
            false,
            "Reply",
            "Add the reply",
            "Leave the reply",
            "Completed",
            "Canceled",
            "Reply text",
        ),
        (
            "ar",
            true,
            "رد",
            "إضافة الرد",
            "ترك الرد",
            "مكتمل",
            "ملغى",
            "نص الرد",
        ),
    ] {
        on_ui_thread(move || {
            let (ui, saved) = window(agreement(lang), "Agreement.pdf", rtl);
            let marks = ui.global::<Markup>();
            let card = |i: usize| marks.get_cards().row_data(i).unwrap();
            marks.set_author("Sara".into());
            ui.invoke_run_command("note".into());
            pump();
            type_words(&ui, "Check it");
            click(ui.window(), reply);
            pump();
            assert!(marks.get_replying() && ui.get_inline_editor_focused());
            assert_eq!(
                (card(OWN).text.as_str(), marks.get_draft().as_str()),
                ("Check it", "")
            );
            // Escape leaves nothing behind.
            type_words(&ui, "no");
            key(&ui, Key::Escape);
            assert!(!marks.get_replying() && marks.get_cards().row_count() == OWN + 1);
            assert_eq!(marks.get_draft(), "Check it");

            // Tab reaches the button that leaves the reply, and adds nothing on the way.
            click(ui.window(), reply);
            pump();
            type_words(&ui, "not this");
            key(&ui, Key::Tab);
            pump();
            assert!(marks.get_replying() && find(ui.window(), leave).is_some());
            assert_eq!(marks.get_draft(), "not this");
            key(&ui, Key::Return);
            pump();
            assert!(!marks.get_replying() && marks.get_cards().row_count() == OWN + 1);

            click(ui.window(), reply);
            pump();
            assert!(find(ui.window(), field).is_some());
            type_words(&ui, "تم اليوم");
            click(ui.window(), add);
            pump();
            assert_eq!(marks.get_cards().row_count(), OWN + 2);
            assert!(card(OWN + 1).reply && !card(OWN).reply);
            assert_eq!(card(OWN + 1).text, "تم اليوم");
            assert_eq!(marks.get_selected(), OWN as i32 + 1);
            // On the page only the comment is there to press.
            assert!(!marks.get_replying());

            marks.invoke_select(OWN as i32);
            pump();
            click(ui.window(), done);
            assert_eq!((card(OWN).state, card(OWN).state_by.as_str()), (3, "Sara"));
            click(ui.window(), done);
            assert_eq!(card(OWN).state, 0);
            click(ui.window(), canceled);
            assert_eq!((card(OWN).state, card(OWN).state_by.as_str()), (4, "Sara"));
            click(ui.window(), done);
            assert_eq!(card(OWN).state, 3);
            // The same decision of somebody else is one more, not a way to take the first back.
            marks.set_author("Omar".into());
            click(ui.window(), done);
            assert_eq!((card(OWN).state, card(OWN).state_by.as_str()), (3, "Omar"));
            click(ui.window(), done);
            assert_eq!((card(OWN).state, card(OWN).state_by.as_str()), (3, "Sara"));
            ui.invoke_organize_undo();
            assert_eq!((card(OWN).state, card(OWN).state_by.as_str()), (3, "Omar"));

            // Beside the text of a reply, the keys that delete do nothing and Escape drops it.
            for back in [Key::Backspace, Key::Delete] {
                click(ui.window(), reply);
                pump();
                type_words(&ui, "not this");
                key(&ui, Key::Tab);
                pump();
                key(&ui, back);
                pump();
                assert!(marks.get_replying() && marks.get_cards().row_count() == OWN + 2);
                assert_eq!(marks.get_draft(), "not this");
                // One press is enough, although the button shows its name in a tooltip.
                key(&ui, Key::Escape);
                pump();
                let (draft, count) = (marks.get_draft(), marks.get_cards().row_count());
                assert!(
                    !marks.get_replying(),
                    "still replying: {draft:?}, {count} cards"
                );
                assert_eq!(count, OWN + 2, "the reply was kept: {draft:?}");
                assert_eq!(marks.get_selected(), OWN as i32);
                // The page has the keyboard again: its Escape lets the comment go.
                marks.set_tool(0);
                key(&ui, Key::Escape);
                pump();
                assert_eq!(marks.get_selected(), -1);
                marks.invoke_select(OWN as i32);
                pump();
            }

            // A reply that is still being written goes into the saved file.
            click(ui.window(), reply);
            pump();
            type_words(&ui, "last");
            with_keys(&ui, &[Key::Control], "s");
            let mut again = Session::open(saved.borrow().last().unwrap().clone()).unwrap();
            let list = &again.comments()[OWN..];
            let texts: Vec<&str> = list.iter().map(|m| m.text.as_str()).collect();
            assert_eq!(texts, ["Check it", "تم اليوم", "last"]);
            assert!(list[2].answers == Some(list[0].id));
            assert_eq!(list[0].state, wathaeq_core::ReviewState::Completed);

            marks.invoke_remove(OWN as i32);
            assert_eq!(marks.get_cards().row_count(), OWN);
            assert!(ui.get_status().contains('2') || rtl);
            let _ = ui.hide();
        });
    }
}

#[test]
fn a_reply_in_a_certified_file_waits_for_the_answer() {
    on_ui_thread(|| {
        let (ui, _) = window(certified_with_note(), "Certified.pdf", false);
        let marks = ui.global::<Markup>();
        marks.set_open(true);
        for (answer, cards) in [(0, 1), (1, 2)] {
            marks.invoke_select(0);
            marks.invoke_reply(0);
            pump();
            type_words(&ui, "ok");
            marks.invoke_commit();
            assert!(!marks.get_question().is_empty());
            assert!(!ui.get_dirty() && marks.get_cards().row_count() == 1);
            marks.invoke_answer(answer);
            pump();
            assert!(!marks.get_replying());
            assert_eq!(marks.get_cards().row_count(), cards);
        }
        assert_eq!(marks.get_cards().row_data(0).unwrap().text, "old");
        let _ = ui.hide();
    });
}

fn type_words(ui: &ViewerWindow, words: &str) {
    for c in words.chars() {
        key(ui, c);
    }
}

#[test]
fn free_areas_and_keyboard_notes_do_not_need_text() {
    on_ui_thread(|| {
        let (ui, _) = window(agreement("ar"), "Agreement.pdf", true);
        let marks = ui.global::<Markup>();
        for tool in 1..=3 {
            marks.invoke_free(0, tool, 20., 20., 90., 40.);
        }
        assert_eq!(marks.get_cards().row_count(), OWN + 3);
        // Too small to have been meant.
        marks.invoke_free(0, 1, 20., 20., 21., 21.);
        assert_eq!(marks.get_cards().row_count(), OWN + 3);
        ui.invoke_run_command("note".into());
        ui.invoke_run_command("note".into());
        assert_eq!(marks.get_cards().row_count(), OWN + 5);
        // A click finds the topmost mark and selects it.
        assert!(marks.invoke_pick(0, 30., 30.));
        assert_eq!(
            marks
                .get_cards()
                .row_data(marks.get_selected() as usize)
                .unwrap()
                .kind,
            3
        );
        assert!(!marks.invoke_pick(0, 300., 5.));
        assert_eq!(marks.get_selected(), -1);
        // Turning the view moves nothing in the file.
        ui.set_rotation(90);
        pump();
        assert!(ui.get_dirty());
        let _ = ui.hide();
    });
}

fn certified() -> Vec<u8> {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R /Perms << /DocMDP 4 0 R >> >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Resources << >> >>",
        "<< /Type /Sig /Filter /Adobe.PPKLite /SubFilter /adbe.pkcs7.detached \
         /Contents <3000> /ByteRange [0 0 0 0] /Reference [<< /TransformMethod /DocMDP \
         /TransformParams << /P 1 >> >>] >>",
    ];
    let mut out = "%PDF-1.7\n".to_string();
    let mut table = "0000000000 65535 f \n".to_string();
    for (i, object) in objects.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", out.len());
        out += &format!("{} 0 obj\n{object}\nendobj\n", i + 1);
    }
    let (start, size) = (out.len(), objects.len() + 1);
    out += &format!(
        "xref\n0 {size}\n{table}trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n"
    );
    out.into_bytes()
}

#[test]
fn a_certified_file_says_what_a_comment_breaks_before_anything_changes() {
    on_ui_thread(|| {
        let (ui, saved) = window(certified(), "Certified.pdf", false);
        let marks = ui.global::<Markup>();
        marks.invoke_free(0, 1, 20., 20., 90., 40.);
        assert!(marks.get_question().contains("allows no changes"));
        assert!(!ui.get_dirty());
        marks.invoke_answer(0);
        assert_eq!(marks.get_question(), "");
        assert_eq!(marks.get_cards().row_count(), 0);
        marks.invoke_free(0, 1, 20., 20., 90., 40.);
        marks.invoke_answer(1);
        assert_eq!(marks.get_cards().row_count(), 1);
        // Said once for comments; a rewrite is worse and is asked about again.
        ui.invoke_organize_save(true, false);
        assert!(marks.get_question().contains("compact save"));
        assert!(saved.borrow().is_empty());
        marks.invoke_answer(0);
        ui.invoke_organize_save(false, false);
        assert_eq!(saved.borrow().len(), 1);
        let _ = ui.hide();
    });
}

#[test]
fn closing_asks_about_comments_and_about_the_signature() {
    on_ui_thread(|| {
        let close = |ui: &ViewerWindow| ui.window().dispatch_event(WindowEvent::CloseRequested);
        let (ui, saved) = window(agreement("en"), "Agreement.pdf", false);
        ui.global::<Markup>().invoke_free(0, 1, 20., 20., 90., 40.);
        close(&ui);
        assert!(ui.window().is_visible());
        let question = ui.global::<CloseQuestion>();
        assert!(question.get_open() && question.get_warning().is_empty());
        question.invoke_answer(CloseAnswer::Save);
        assert_eq!(saved.borrow().len(), 1);
        wait_until("closed window", || !ui.window().is_visible());

        // One question, not two, for a certified file.
        let (ui, saved) = window(certified(), "Certified.pdf", false);
        let marks = ui.global::<Markup>();
        marks.invoke_free(0, 1, 20., 20., 90., 40.);
        marks.invoke_answer(1);
        ui.set_save_compact(true);
        close(&ui);
        let question = ui.global::<CloseQuestion>();
        assert!(question.get_open());
        assert!(question.get_warning().contains("compact save"));
        question.invoke_answer(CloseAnswer::Save);
        assert_eq!(marks.get_question(), "");
        assert_eq!(saved.borrow().len(), 1);
        wait_until("closed window", || !ui.window().is_visible());
    });
}

#[test]
fn a_viewer_that_cannot_save_offers_no_comments() {
    on_ui_thread(|| {
        let session = Session::open(agreement("en")).unwrap();
        let ui = wathaeq_slint::window(session, false).unwrap();
        let marks = ui.global::<Markup>();
        assert!(!marks.get_available());
        ui.invoke_run_command("note".into());
        ui.invoke_run_command("comments".into());
        assert!(!marks.get_open() && !ui.get_dirty());
    });
}

#[test]
#[ignore = "writes headless PNGs to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    on_ui_thread(move || {
        for (lang, rtl, title) in [
            ("ar", true, "توريد_المختبر.pdf"),
            ("en", false, "Studio-Equipment.pdf"),
        ] {
            let bytes = agreement(lang);
            let (ui, _) = window(bytes.clone(), title, rtl);
            let paper = ui.global::<wathaeq_slint::PageView>();
            paper.on_remember(|_| {});
            let marks = ui.global::<Markup>();
            marks.set_author(if rtl { "سارة" } else { "Sara" }.into());
            for (nth, tool) in [(3, 1), (9, 2), (15, 3)] {
                let (_, a, b) = word(&bytes, nth, 4);
                drag_word(&ui, a, b);
                marks.invoke_press(tool);
            }
            marks.invoke_place_note(0, 520., 300.);
            marks.set_draft(
                if rtl {
                    "هل السعر شامل الضريبة؟"
                } else {
                    "Does the price include tax?"
                }
                .into(),
            );
            marks.invoke_commit();
            assert_eq!(marks.get_cards().row_count(), OWN + 4);
            let note = marks.get_selected();
            marks.invoke_reply(note);
            marks.set_draft(
                if rtl {
                    "نعم، شامل"
                } else {
                    "Yes, it does"
                }
                .into(),
            );
            marks.invoke_commit();
            marks.invoke_select(note);
            marks.invoke_set_state(note, 3);
            assert_eq!(marks.get_cards().row_count(), OWN + 5);
            let size = LogicalSize::new(1440., 900.);
            let scale_factor = 2.;
            ui.window()
                .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
            ui.window().set_size(size.to_physical(scale_factor));
            ui.window().dispatch_event(WindowEvent::Resized { size });
            // The list, from its last card up: the note and the reply to it.
            pump();
            ui.window().take_snapshot().unwrap();
            ui.window().dispatch_event(WindowEvent::PointerScrolled {
                position: LogicalPosition::new(if rtl { 130. } else { 1310. }, 400.),
                delta_x: 0.,
                delta_y: -2000.,
            });
            for (theme, dark) in [("dark", true), ("light", false)] {
                ui.set_dark(dark);
                paper.set_choice(if dark { 1 } else { -1 });
                // Drawing asks the page worker for pages; draw again until they are in.
                for _ in 0..15 {
                    ui.window().take_snapshot().unwrap();
                    pump();
                    std::thread::sleep(Duration::from_millis(100));
                }
                let shot = ui.window().take_snapshot().unwrap();
                if dark {
                    let page = maktab_kit::paper::THEMES[0].page;
                    let count = shot
                        .as_bytes()
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .filter(|px| px[..3] == page)
                        .count();
                    assert!(count > 100_000, "{lang}: a highlight turned the page white");
                }
                let png = encode_png(shot.width(), shot.height(), shot.as_bytes()).unwrap();
                std::fs::write(dir.join(format!("retina-{lang}-marks-{theme}.png")), png).unwrap();
            }
            let _ = ui.hide();
        }
    });
}

/// `certified()` with a note another app left on the page.
fn certified_with_note() -> Vec<u8> {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R /Perms << /DocMDP 4 0 R >> >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Resources << >> /Annots [5 0 R] >>",
        "<< /Type /Sig /Filter /Adobe.PPKLite /SubFilter /adbe.pkcs7.detached \
         /Contents <3000> /ByteRange [0 0 0 0] /Reference [<< /TransformMethod /DocMDP \
         /TransformParams << /P 1 >> >>] >>",
        "<< /Type /Annot /Subtype /Text /Rect [20 260 40 280] /Contents (old) /C [1 1 0] /F 4 >>",
    ];
    pdf(&objects)
}

/// A page with so many notes, each as long as a note may be.
fn long_notes(count: usize) -> Vec<u8> {
    let note = "<< /Type /Annot /Subtype /Text /Rect [20 260 40 280] /Contents 4 0 R >> ";
    let page = format!(
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Resources << >> /Annots [{}] >>",
        note.repeat(count)
    );
    let text = format!("({})", "a".repeat(32_000));
    pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        &page,
        &text,
    ])
}

fn pdf(objects: &[&str]) -> Vec<u8> {
    let mut out = "%PDF-1.7\n".to_string();
    let mut table = "0000000000 65535 f \n".to_string();
    for (i, object) in objects.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", out.len());
        out += &format!("{} 0 obj\n{object}\nendobj\n", i + 1);
    }
    let (start, size) = (out.len(), objects.len() + 1);
    out += &format!(
        "xref\n0 {size}\n{table}trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n"
    );
    out.into_bytes()
}

#[test]
fn a_second_note_keeps_the_words_of_the_first() {
    on_ui_thread(|| {
        let (ui, _) = window(agreement("en"), "Agreement.pdf", false);
        let marks = ui.global::<Markup>();
        ui.invoke_focus_viewer();
        with_keys(&ui, &[Key::Control, Key::Shift], "M");
        pump();
        assert!(ui.get_inline_editor_focused());
        for c in "first".chars() {
            key(&ui, c);
        }
        with_keys(&ui, &[Key::Control, Key::Shift], "M");
        pump();
        let texts: Vec<_> = marks.get_cards().iter().map(|c| c.text).collect();
        assert_eq!(texts.len(), OWN + 2);
        assert!(texts.iter().any(|t| t == "first"), "{texts:?}");
        let _ = ui.hide();
    });
}

#[test]
fn one_answer_covers_every_change_that_waited_for_it() {
    on_ui_thread(|| {
        let (ui, _) = window(certified_with_note(), "Certified.pdf", false);
        let marks = ui.global::<Markup>();
        marks.set_open(true);
        marks.invoke_select(0);
        marks.set_draft("new words".into());
        marks.invoke_recolor(0, 2);
        assert_ne!(marks.get_question(), "");
        marks.invoke_answer(1);
        let card = marks.get_cards().row_data(0).unwrap();
        assert_eq!((card.text.as_str(), card.ink_index), ("new words", 2));
        let _ = ui.hide();
    });
}

#[test]
fn typed_words_survive_everything_else_a_person_does() {
    on_ui_thread(|| {
        let (ui, _) = window(agreement("en"), "Agreement.pdf", false);
        let marks = ui.global::<Markup>();
        let text = |row: usize| marks.get_cards().row_data(row).unwrap().text;
        ui.invoke_run_command("note".into());
        pump();
        // A tool, an area, another comment, another page order and a redo.
        let steps: [(&str, &dyn Fn()); 6] = [
            ("tool", &|| marks.invoke_free(0, 1, 20., 20., 90., 40.)),
            ("select", &|| marks.invoke_select(0)),
            ("page", &|| {
                marks.invoke_pick(0, 300., 5.);
            }),
            ("organize", &|| {
                ui.set_organize_mode(true);
                pump();
                ui.invoke_organize_rotate_page(0, 90);
                ui.set_organize_mode(false);
                pump();
            }),
            ("redo", &|| ui.invoke_organize_redo()),
            ("remove", &|| marks.invoke_remove(0)),
        ];
        for (word, step) in steps {
            marks.invoke_select(OWN as i32);
            pump();
            marks.set_draft(word.into());
            step();
            pump();
            let kept = (0..marks.get_cards().row_count()).any(|r| text(r) == word);
            assert!(kept, "lost: {word}");
        }
        let _ = ui.hide();
    });
}

#[test]
fn a_save_waits_for_the_question_and_cancel_drops_everything() {
    on_ui_thread(|| {
        let (ui, saved) = window(certified_with_note(), "Certified.pdf", false);
        let marks = ui.global::<Markup>();
        marks.set_open(true);
        marks.invoke_select(0);
        marks.set_draft("new words".into());
        ui.invoke_organize_save(false, false);
        assert_ne!(marks.get_question(), "");
        assert!(saved.borrow().is_empty(), "never without the words");
        marks.invoke_answer(0);
        assert!(saved.borrow().is_empty() && !ui.get_dirty());
        assert_eq!(marks.get_draft(), "old");

        marks.set_draft("new words".into());
        ui.invoke_organize_save(false, false);
        marks.invoke_answer(1);
        let mut again = Session::open(saved.borrow().last().unwrap().clone()).unwrap();
        assert_eq!(again.comments()[0].text, "new words");
        let _ = ui.hide();
    });
}

/// The rules are the kit's, and tested there.
#[test]
fn the_arrows_and_home_follow_arabic_text_in_a_note() {
    on_ui_thread(|| {
        let (ui, _) = window(agreement("ar"), "Agreement.pdf", true);
        ui.invoke_run_command("note".into());
        pump();
        type_words(&ui, "بحر");
        key(&ui, Key::Home);
        type_words(&ui, "م");
        // Over one letter, to the left.
        key(&ui, Key::LeftArrow);
        type_words(&ui, "و");
        assert_eq!(ui.global::<Markup>().get_draft(), "مبوحر");
        let _ = ui.hide();
    });
}

#[test]
fn filtered_rows_edit_the_right_comment_and_share_only_matches() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, _) = window(agreement("en"), "Agreement.pdf", rtl);
            let m = ui.global::<Markup>();
            m.set_author("ليلى".into());
            m.invoke_place_note(0, -1., -1.);
            m.set_draft("Review <script>".into());
            m.invoke_commit();
            m.set_search_comments("@ليلى".into());
            m.set_filter_kind(4);
            m.set_sort_comments(1);
            m.invoke_refilter();
            assert_eq!(m.get_cards().row_count(), 1);
            m.invoke_select(0);
            assert_eq!(m.get_draft(), "Review <script>");
            let path =
                std::env::temp_dir().join(format!("wathaeq-{}-{rtl}.html", std::process::id()));
            m.invoke_exchange(2, path.to_str().unwrap().into());
            let html = std::fs::read_to_string(&path).unwrap();
            std::fs::remove_file(path).unwrap();
            assert!(html.contains(if rtl { "dir=\"rtl\"" } else { "dir=\"ltr\"" }));
            assert!(html.contains("&lt;script&gt;"));
            assert_eq!(html.matches("<article>").count(), 1);
            m.invoke_remove(0);
            assert_eq!(m.get_cards().row_count(), 0);
            ui.hide().unwrap();
        }
    });
}

#[test]
fn an_export_says_how_many_comments_are_not_in_the_file() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            // The agreement has a highlight and typed text, which no export takes along.
            let (ui, _) = window(agreement("en"), "Agreement.pdf", rtl);
            let m = ui.global::<Markup>();
            m.set_author("Sara".into());
            m.invoke_place_note(0, -1., -1.);
            m.set_draft("Check it".into());
            m.invoke_commit();
            assert_eq!(m.get_cards().row_count(), OWN + 1);
            let all = if rtl {
                "حُفظت التعليقات"
            } else {
                "Comments saved"
            };
            for (mode, ending) in [(1, "xfdf"), (1, "fdf"), (1, "json"), (3, "annot.json")] {
                let name = format!("wathaeq-left-out-{}-{rtl}.{ending}", std::process::id());
                let path = std::env::temp_dir().join(name);
                let share = || m.invoke_exchange(mode, path.to_str().unwrap().into());

                m.set_filter_kind(0);
                m.invoke_refilter();
                share();
                let said = ui.get_status();
                assert_ne!(said, all, "{ending}");
                let expected = if rtl {
                    "عدد التعليقات المحفوظة: 2. عدد التعليقات التي لم تُحفظ لأن هذا التصدير لا يدعمها: 1."
                } else {
                    "Comments saved: 2. Left out because this export does not support them: 1."
                };
                assert_eq!(said, expected, "{ending}");
                assert_eq!(ui.get_error_text(), "");
                std::fs::remove_file(&path).unwrap();

                // Only the note.
                m.set_filter_kind(4);
                m.invoke_refilter();
                share();
                assert_eq!(ui.get_status(), all, "{ending}");
                std::fs::remove_file(&path).unwrap();

                // Only the typed text: there is nothing to write.
                m.set_filter_kind(5);
                m.invoke_refilter();
                share();
                assert_ne!(ui.get_status(), all, "{ending}");
                let expected = if rtl {
                    "لم يُحفظ أي تعليق. عدد التعليقات التي لا يدعمها هذا التصدير: 1."
                } else {
                    "No comments were saved. Comments that this export does not support: 1."
                };
                assert_eq!(ui.get_error_text(), expected, "{ending}");
                assert!(!path.exists(), "{ending}");
            }
            let _ = ui.hide();
        }
    });
}

#[test]
fn certificate_panel_checks_loaded_document_in_both_languages() {
    on_ui_thread(|| {
        for (lang, expected) in [("en", "No signatures"), ("ar", "لا توجد توقيعات")] {
            let (ui, saved) = window(agreement(lang), "Agreement.pdf", lang == "ar");
            assert!(ui.get_certificate_enabled());
            ui.invoke_certificate_action(0, "".into(), "".into(), false);
            assert_eq!(ui.get_certificate_report().as_str(), expected);
            assert!(saved.borrow().is_empty());
        }
    });
}

#[test]
fn a_list_that_was_cut_short_is_neither_exported_nor_imported_into() {
    on_ui_thread(|| {
        // Nine of these are more than is read of one page.
        for (rtl, count) in [(false, 2), (false, 9), (true, 9)] {
            let capped = count == 9;
            let (ui, _) = window(long_notes(count), "Long.pdf", rtl);
            let m = ui.global::<Markup>();
            m.set_can_share(true);
            m.set_open(true);
            m.invoke_refilter();
            common::settle(ui.window());
            assert_eq!(m.get_cards().row_count(), count);
            assert_eq!(m.get_capped(), capped);
            for (en, ar, whole) in [
                ("Import comments", "استيراد التعليقات", true),
                ("Export comments", "تصدير التعليقات", true),
                (
                    "Export W3C Web Annotations",
                    "تصدير تعليقات الويب (W3C)",
                    true,
                ),
                ("Save summary", "حفظ الملخص", false),
            ] {
                let label = if rtl { ar } else { en };
                assert_eq!(enabled(ui.window(), label), !(capped && whole), "{label}");
            }

            let path = |ending: &str| {
                let name = format!("wathaeq-cut-{}-{rtl}-{count}.{ending}", std::process::id());
                std::env::temp_dir().join(name)
            };
            let refusal = if rtl {
                "لا يمكن تصدير التعليقات أو استيرادها لأنها أكثر من أن تُقرأ كلها كاملة."
            } else {
                "Comments cannot be exported or imported, because there are too many to read all of them in full."
            };
            for (mode, ending) in [(1, "xfdf"), (1, "fdf"), (1, "json"), (3, "annot.json")] {
                let path = path(ending);
                ui.set_error_text("".into());
                m.invoke_exchange(mode, path.to_str().unwrap().into());
                assert_eq!(ui.get_error_text(), if capped { refusal } else { "" });
                assert_eq!(path.exists(), !capped, "{ending}");
                let _ = std::fs::remove_file(path);
            }

            let html = path("html");
            m.invoke_exchange(2, html.to_str().unwrap().into());
            assert_eq!(ui.get_error_text(), "");
            let summary = std::fs::read_to_string(&html).unwrap();
            std::fs::remove_file(html).unwrap();
            assert_eq!(summary.matches("<article>").count(), count);

            let new = path("new.xfdf");
            let note = r#"<xfdf><annots><text page="0" rect="60,60,80,80"><contents>New</contents></text></annots></xfdf>"#;
            std::fs::write(&new, note).unwrap();
            m.invoke_exchange(0, new.to_str().unwrap().into());
            std::fs::remove_file(new).unwrap();
            pump();
            assert_eq!(ui.get_error_text(), if capped { refusal } else { "" });
            assert_eq!(ui.get_dirty(), !capped);
            let count = if capped { count } else { count + 1 };
            assert_eq!(m.get_cards().row_count(), count);
            let _ = ui.hide();
        }
    });
}
