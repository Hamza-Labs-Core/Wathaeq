// SPDX-License-Identifier: MPL-2.0
//! Blacking out through the real window: marking, the new file, and what stays as it was.
mod common;

use common::{
    cropped, hold, key, let_go, line_at, move_to, on_ui_thread, pages, picture, settle, tap,
    wait_until, wheel,
};
use slint::{
    platform::{Key, PointerEventButton, WindowEvent},
    ComponentHandle, LogicalPosition, Model,
};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use wathaeq_core::{Allowed, Document, EditSession, Limits, Protection, SaveMode};
use wathaeq_slint::{Bookmarks, Markup, PartsWriter, Redacting, TabSet, ViewerWindow};

/// Writes the copy beside the file, as the app does.
struct Beside;

impl PartsWriter for Beside {
    fn extracted(&self, _: &Path, _: &[u8]) -> std::io::Result<PathBuf> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    fn redacted(&self, source: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
        let path = source.with_file_name("new.pdf");
        std::fs::write(&path, bytes)?;
        Ok(path)
    }
    fn folder(&self, _: &Path) -> std::io::Result<PathBuf> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    fn part(&self, _: &Path, _: &str, _: &[u8]) -> std::io::Result<()> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    fn abandon(&self, _: &Path, _: &[String]) {}
}

struct Folder(PathBuf);
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sample(rtl: bool) -> Vec<u8> {
    let lang = if rtl { "ar" } else { "en" };
    let path = format!("../docs/samples/agreement-{lang}.pdf");
    std::fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(path)).unwrap()
}

fn window(name: &str, rtl: bool, bytes: &[u8]) -> (ViewerWindow, Rc<TabSet>, Folder) {
    let folder = std::env::temp_dir().join(format!("wathaeq-black-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let title = if rtl { "عقد.pdf" } else { "agreement.pdf" };
    let file = folder.join(title);
    std::fs::write(&file, bytes).unwrap();
    let (ui, tabs, _, _) = common::tabbed(rtl);
    tabs.set_parts_writer(Arc::new(Beside));
    tabs.open(file);
    settle(ui.window());
    (ui, tabs, Folder(folder))
}

fn open(bytes: Vec<u8>) -> Document {
    Document::open(bytes, Limits::standalone()).unwrap()
}

fn text(doc: &Document) -> String {
    doc.page_text(0).unwrap().text.clone()
}

/// Select the `nth` place where `word` is.
fn select(ui: &ViewerWindow, bytes: &[u8], word: &str, nth: usize) {
    let doc = open(bytes.to_vec());
    let page = doc.page_text(0).unwrap();
    let (start, _) = page.text.match_indices(word).nth(nth).unwrap();
    let glyphs: Vec<_> = page
        .glyphs
        .iter()
        .filter(|g| g.byte_start >= start && g.byte_end <= start + word.len())
        .collect();
    let (a, b) = (glyphs[0].rect, glyphs[glyphs.len() - 1].rect);
    let y = a.y + a.h / 2.;
    let (from, to) = if a.x < b.x {
        (a.x + 0.1, b.x + b.w - 0.1)
    } else {
        (a.x + a.w - 0.1, b.x + 0.1)
    };
    ui.invoke_select(0, from, y, false);
    ui.invoke_select(0, to, y, true);
}

fn search(ui: &ViewerWindow, word: &str) {
    ui.invoke_find(word.into(), false);
    wait_until("search results", || {
        !ui.get_status().is_empty() && !ui.get_status().contains('…')
    });
    settle(ui.window());
}

fn finish(ui: &ViewerWindow) {
    wait_until("the new file", || !ui.global::<Redacting>().get_busy());
    settle(ui.window());
}

/// No password.
fn none() -> String {
    String::new()
}

#[test]
fn marked_words_are_gone_from_the_copy_and_the_file_stays() {
    on_ui_thread(|| {
        for (rtl, word) in [(false, "equipment"), (true, "توريد")] {
            let bytes = sample(rtl);
            let before = text(&open(bytes.clone()));
            let times = before.matches(word).count();
            assert!(times > 1, "{before}");
            let (ui, tabs, folder) = window("words", rtl, &bytes);
            let red = ui.global::<Redacting>();
            assert!(red.get_available());
            select(&ui, &bytes, word, 0);
            ui.invoke_run_command("redact".into());
            settle(ui.window());
            assert!(red.get_open());
            assert_eq!(red.get_count(), 1, "the selection is marked at once");
            assert_eq!(red.invoke_boxes(0, 0).row_count(), 1);
            red.invoke_apply();
            assert!(red.get_busy());
            finish(&ui);

            let new = std::fs::read(folder.0.join("new.pdf")).unwrap();
            let after = text(&open(new));
            assert_eq!(after.matches(word).count(), times - 1, "{after}");
            assert_eq!(tabs.path(), Some(folder.0.join("new.pdf")));
            let report = red.get_report();
            assert!(report.contains("new.pdf"), "{report}");
            // The spaces beside a word can touch its area. No other letter does.
            let seen = |text: &str| text.chars().filter(|c| !c.is_whitespace()).count();
            let count = word.chars().count();
            assert_eq!(seen(&before) - seen(&after), count, "{after}");
            let letters = if rtl { "الحروف: " } else { "letters: " };
            let said = |n| report.contains(&format!("{letters}{n}"));
            assert!((count..=count + 2).any(said), "{report}");
            assert!(!red.get_open());
            assert_eq!(red.get_count(), 0);
            // The file that was open is as it was, without a change waiting to be saved.
            let file = std::fs::read_dir(&folder.0)
                .unwrap()
                .map(|f| f.unwrap().path())
                .find(|p| !p.ends_with("new.pdf"))
                .unwrap();
            assert_eq!(std::fs::read(file).unwrap(), bytes);
            tabs.select(0);
            settle(ui.window());
            assert!(!ui.get_dirty());
            assert_eq!(red.get_report(), "", "it was about the other file");
            let _ = ui.hide();
        }
    });
}

#[test]
fn search_results_are_marked_together_and_taken_back_together() {
    on_ui_thread(|| {
        let bytes = sample(false);
        let (ui, _tabs, folder) = window("found", false, &bytes);
        let red = ui.global::<Redacting>();
        ui.invoke_run_command("redact".into());
        red.invoke_mark_found();
        assert!(ui.get_status().contains("Search"), "{}", ui.get_status());
        red.invoke_add_area(0, 10., 10., 60., 40.);
        red.invoke_add_area(0, 10., 10., 11., 11.);
        assert_eq!(red.get_count(), 1, "a slip of the hand marks nothing");

        search(&ui, "Studio");
        red.invoke_mark_found();
        let all = red.get_count();
        assert!(all > 2, "{all}");
        red.invoke_mark_found();
        assert_eq!(red.get_count(), all, "nothing is marked twice");
        ui.invoke_focus_viewer();
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: Key::Control.into(),
        });
        key(ui.window(), "z");
        ui.window().dispatch_event(WindowEvent::KeyReleased {
            text: Key::Control.into(),
        });
        assert_eq!(red.get_count(), 1);

        // Closing keeps the marks for the next time.
        key(ui.window(), Key::Escape);
        assert!(!red.get_open());
        assert_eq!(ui.global::<Markup>().get_tool(), 0);
        ui.invoke_run_command("redact".into());
        red.invoke_mark_found();
        assert_eq!(red.get_count(), all);
        red.invoke_apply();
        finish(&ui);
        let after = text(&open(std::fs::read(folder.0.join("new.pdf")).unwrap()));
        assert!(!after.to_lowercase().contains("studio"), "{after}");
    });
}

#[test]
fn marks_leave_when_the_pages_change() {
    on_ui_thread(|| {
        let bytes = sample(false);
        let (ui, _tabs, folder) = window("pages", false, &bytes);
        let red = ui.global::<Redacting>();
        ui.invoke_run_command("redact".into());
        red.invoke_add_area(0, 10., 10., 60., 40.);
        // A comment moves nothing.
        let marks = ui.global::<Markup>();
        marks.invoke_place_note(0, 520., 300.);
        assert_eq!(red.get_count(), 1);
        // Nor does a title, and the bar says that titles are left out.
        let titles = ui.global::<Bookmarks>();
        titles.invoke_add(0, 0.0);
        titles.set_draft("A title".into());
        titles.invoke_settle(true);
        assert_eq!((red.get_count(), red.get_has_outline()), (1, true));
        ui.invoke_organize_insert_blank();
        settle(ui.window());
        assert_eq!(red.get_count(), 0);
        red.invoke_apply();
        assert!(!red.get_busy());
        assert!(
            ui.get_error_text().contains("Mark"),
            "{}",
            ui.get_error_text()
        );
        assert!(!folder.0.join("new.pdf").exists());
    });
}

#[test]
fn a_locked_file_needs_a_choice_first() {
    on_ui_thread(|| {
        let word: String = (0..9u8).map(|i| char::from(b'c' + i)).collect();
        let mut edit = EditSession::open(sample(false), Limits::standalone()).unwrap();
        let lock = Protection::new(&word, &none(), Allowed::default()).unwrap();
        edit.protect(Some(lock)).unwrap();
        let bytes = edit.save_bytes(SaveMode::Compact).unwrap();
        let (ui, _tabs, folder) = window("locked", false, &bytes);
        ui.invoke_unlock_password(word.as_str().into());
        settle(ui.window());
        let red = ui.global::<Redacting>();
        ui.invoke_run_command("redact".into());
        red.invoke_add_area(0, 10., 10., 200., 100.);
        red.invoke_apply();
        assert!(!red.get_busy());
        let said = ui.get_error_text();
        assert!(said.contains("encrypted"), "{said}");
        assert_eq!(red.get_count(), 1);
        ui.set_allow_decrypt_save(true);
        red.invoke_apply();
        finish(&ui);
        open(std::fs::read(folder.0.join("new.pdf")).unwrap());
    });
}

/// `retina-{ar,en}-black-out-{dark,light}.png` and `…-blacked-out-…`, made on CI.
#[test]
#[ignore = "writes pictures to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    on_ui_thread(move || {
        for (lang, rtl, words) in [
            ("ar", true, ["توريد", "التوريد"]),
            ("en", false, ["Studio", "deposit"]),
        ] {
            let bytes = sample(rtl);
            let (ui, _tabs, _folder) = window("shots", rtl, &bytes);
            let paper = ui.global::<wathaeq_slint::PageView>();
            paper.on_remember(|_| {});
            let red = ui.global::<Redacting>();
            ui.invoke_run_command("redact".into());
            for word in words {
                select(&ui, &bytes, word, 0);
                red.invoke_mark();
            }
            red.invoke_add_area(0, 180., 280., 420., 330.);
            assert_eq!(red.get_count(), 3);
            for step in ["black-out", "blacked-out"] {
                for (theme, dark) in [("dark", true), ("light", false)] {
                    ui.set_dark(dark);
                    paper.set_choice(if dark { 1 } else { -1 });
                    picture(&ui, &dir.join(format!("retina-{lang}-{step}-{theme}.png")));
                }
                if red.get_open() {
                    red.invoke_apply();
                    finish(&ui);
                }
            }
            let _ = ui.hide();

            // The question about a page that cannot be read well enough.
            let (ui, _tabs, _folder) = window("shots-unclear", rtl, &unclear(FRAME));
            let red = ui.global::<Redacting>();
            ui.invoke_run_command("redact".into());
            red.invoke_add_area(0, 35., 85., 80., 110.);
            for step in ["choices", "picture"] {
                for (theme, dark) in [("dark", true), ("light", false)] {
                    ui.set_dark(dark);
                    picture(
                        &ui,
                        &dir.join(format!("retina-{lang}-black-out-{step}-{theme}.png")),
                    );
                }
                if step == "choices" {
                    red.invoke_apply();
                    finish(&ui);
                }
            }
            let _ = ui.hide();
        }
    });
}

/// Text that is the frame of a surface, so no letter can go alone. All of it can be drawn.
const FRAME: &str = "0 0 1 rg BT /F1 20 Tf 7 Tr 40 200 Td (SECRET kept) Tj ET 0 0 400 300 re f";

/// A page with such content, an outline, and an attached file. Nobody can read font F2.
fn unclear(content: &str) -> Vec<u8> {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R \
         /Names << /EmbeddedFiles << /Names [(a) 7 0 R] >> >> /AcroForm << /Fields [9 0 R] >> >>"
            .to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R /Resources \
         << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Courier >> \
         /F2 << /Type /Font /Subtype /Type0 /BaseFont /None >> >> >> >>"
            .into(),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
        "<< /Type /Outlines /First 6 0 R /Last 6 0 R /Count 1 >>".into(),
        "<< /Title (HEADING) /Parent 5 0 R /Dest [3 0 R /Fit] >>".into(),
        "<< /Type /Filespec /F (name.txt) /EF << /F 8 0 R >> >>".into(),
        "<< /Type /EmbeddedFile /Length 6 >>\nstream\nSECRET\nendstream".into(),
        "<< /FT /Tx /T (none) /V (SECRET) >>".into(),
    ];
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut table = String::from("0000000000 65535 f \n");
    for (i, body) in objects.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", out.len());
        out.extend(format!("{} 0 obj\n{body}\nendobj\n", i + 1).bytes());
    }
    let at = out.len();
    let size = objects.len() + 1;
    out.extend(
        format!("xref\n0 {size}\n{table}trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{at}\n%%EOF\n")
            .bytes(),
    );
    out
}

/// Something on the screen by what a screen reader calls it.
fn named(ui: &ViewerWindow, label: &str) -> Option<i_slint_backend_testing::ElementHandle> {
    i_slint_backend_testing::ElementHandle::find_by_accessible_label(ui, label).next()
}

#[test]
fn what_is_left_out_is_said_before_and_a_picture_needs_a_yes() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let say = |en: &'static str, ar: &'static str| if rtl { ar } else { en };
            let (ui, _tabs, folder) = window("unclear", rtl, &unclear(FRAME));
            let red = ui.global::<Redacting>();
            let new = folder.0.join("new.pdf");
            ui.invoke_run_command("redact".into());
            settle(ui.window());
            let outline = say("Keep the outline", "إبقاء الفهرس");
            let attached = say("Keep the attached files", "إبقاء الملفات المرفقة");
            let hidden = say(
                "Keep hidden layers, form fields and comments",
                "إبقاء الطبقات والحقول والتعليقات المخفية",
            );
            assert!(named(&ui, outline).is_none(), "nothing is marked yet");
            red.invoke_add_area(0, 35., 85., 80., 110.);
            settle(ui.window());
            for label in [outline, attached, hidden] {
                let tick = named(&ui, label).unwrap();
                assert_eq!(tick.accessible_checked(), Some(false), "{label}");
            }
            named(&ui, outline)
                .unwrap()
                .invoke_accessible_default_action();
            assert!(red.get_keep_outline() && !red.get_keep_attachments());

            // The page cannot be read, so the bar asks, and no file is made.
            red.invoke_apply();
            finish(&ui);
            assert_eq!(red.get_question(), "1");
            assert!(!new.exists() && ui.get_error_text().is_empty());
            let yes = say("Save This Page as a Picture", "حفظ هذه الصفحة كصورة");
            assert!(named(&ui, yes).is_some());
            named(&ui, say("Cancel", "إلغاء"))
                .unwrap()
                .invoke_accessible_default_action();
            settle(ui.window());
            assert_eq!(red.get_question(), "");
            assert!(!new.exists() && red.get_count() == 1);

            // Another mark takes the question away, since it was about other marks.
            red.invoke_apply();
            finish(&ui);
            red.invoke_add_area(0, 200., 85., 280., 110.);
            assert_eq!(red.get_question(), "");
            red.invoke_apply();
            finish(&ui);
            settle(ui.window());
            // It has the keyboard.
            key(ui.window(), Key::Return);
            finish(&ui);
            let doc = open(std::fs::read(&new).unwrap());
            assert_eq!(text(&doc), "");
            let kept = wathaeq_core::redact::extras(&doc);
            assert!(kept.outline && !kept.attachments && !kept.hidden);
            let report = red.get_report();
            for part in [
                say("Pages that are pictures now: 1", "صارت صورًا: 1"),
                say("outline was kept", "أُبقي فهرسه"),
                say("attached files: 1", "الملفات المرفقة: 1"),
                say("removed or emptied: 1", "حُذفت أو أُفرغت: 1"),
            ] {
                assert!(report.contains(part), "{report}");
            }
            let _ = ui.hide();
        }
    });
}

#[test]
fn a_page_that_cannot_be_shown_whole_does_not_become_a_picture() {
    on_ui_thread(|| {
        let bytes = unclear("BT /F2 10 Tf 40 200 Td <8182> Tj ET");
        let (ui, _tabs, folder) = window("undrawn", false, &bytes);
        let red = ui.global::<Redacting>();
        ui.invoke_run_command("redact".into());
        red.invoke_add_area(0, 35., 85., 80., 110.);
        red.invoke_apply();
        finish(&ui);
        assert_eq!(red.get_question(), "1");
        red.invoke_answer(true);
        finish(&ui);
        let said = ui.get_error_text();
        assert!(said.contains("can't be shown"), "{said}");
        assert!(!folder.0.join("new.pdf").exists());
        assert_eq!(red.get_count(), 1, "the marks stay");
    });
}

const LINES: [&str; 6] = ["line a", "line b", "line c", "line d", "line e", "line f"];

/// Six pages at their own size, with the tool for black marks in hand. Where the first line is.
fn dragging(name: &str, bytes: &[u8]) -> (ViewerWindow, Rc<TabSet>, Folder, (f32, f32)) {
    let (ui, tabs, folder) = window(name, false, bytes);
    ui.set_zoom(1.);
    ui.invoke_run_command("redact".into());
    settle(ui.window());
    assert_eq!(ui.global::<Markup>().get_tool(), 5);
    let at = line_at(&ui, LINES[0]);
    (ui, tabs, folder, at)
}

fn other(ui: &ViewerWindow, button: PointerEventButton, (x, y): (f32, f32), down: bool) {
    let position = LogicalPosition::new(x, y);
    ui.window().dispatch_event(if down {
        WindowEvent::PointerPressed { position, button }
    } else {
        WindowEvent::PointerReleased { position, button }
    });
}

/// How many places each page shows as selected.
fn chosen(ui: &ViewerWindow) -> Vec<usize> {
    (0..ui.get_pages())
        .map(|p| ui.invoke_highlights(p, 0).row_count())
        .collect()
}

#[test]
fn a_left_press_while_the_right_button_is_down_starts_nothing() {
    on_ui_thread(|| {
        let extra = "/Annots [<< /Type /Annot /Subtype /Link /Rect [20 60 390 200] \
                     /A << /S /URI /URI (https://example.com/) >> >>]";
        let bytes = cropped(&LINES, extra, "");
        let (ui, _tabs, _folder, (x, y)) = dragging("buttons", &bytes);
        let black = ui.global::<Redacting>();
        let marks = ui.global::<Markup>();
        for tool in [5, 0] {
            marks.set_tool(tool);
            settle(ui.window());
            // On an empty place of the page.
            let at = (x + 100., y + 40.);
            move_to(&ui, at);
            other(&ui, PointerEventButton::Right, at, true);
            hold(&ui, at);
            move_to(&ui, (x + 200., 1100.));
            let_go(&ui, (x + 200., 1100.));
            other(&ui, PointerEventButton::Right, (x + 200., 1100.), false);
            settle(ui.window());
            assert_eq!(black.get_count(), 0);
        }
        assert_eq!(ui.get_pending_link_url(), "");
        tap(ui.window(), (x + 50., y + 137.));
        assert_eq!(ui.get_pending_link_url(), "https://example.com/");
    });
}

#[test]
fn another_button_during_a_drag_lets_go_of_the_mark_and_the_selection() {
    on_ui_thread(|| {
        let (ui, _tabs, _folder, (x, y)) = dragging("right", &pages(&LINES));
        let black = ui.global::<Redacting>();
        let (start, end) = ((x - 10., y), (x + 100., y + 318.));
        for button in [PointerEventButton::Right, PointerEventButton::Middle] {
            for left_first in [false, true] {
                hold(&ui, start);
                move_to(&ui, end);
                assert_eq!(chosen(&ui)[..3], [1, 1, 0]);
                other(&ui, button, end, true);
                if left_first {
                    let_go(&ui, end);
                    other(&ui, button, end, false);
                } else {
                    other(&ui, button, end, false);
                    let_go(&ui, end);
                }
                assert_eq!((chosen(&ui), black.get_count()), (vec![0; 6], 0));
            }
        }

        // The release never came: the next press ends the old drag and starts nothing.
        hold(&ui, start);
        move_to(&ui, end);
        hold(&ui, (x - 10., y + 318.));
        let_go(&ui, end);
        assert_eq!((chosen(&ui), black.get_count()), (vec![0; 6], 0));

        // The next drag marks as always.
        hold(&ui, start);
        move_to(&ui, end);
        let_go(&ui, end);
        assert!(black.get_count() > 0);
    });
}

#[test]
fn a_drag_is_dropped_when_its_page_goes_away_under_the_button() {
    for (what, on_text) in [
        ("tab", false),
        ("turn", false),
        ("page", false),
        ("window", false),
        ("tab", true),
        ("turn", true),
        ("page", true),
        ("window", true),
    ] {
        on_ui_thread(move || {
            let bytes = pages(&LINES);
            let (ui, tabs, folder, _) = dragging(&format!("away-{what}-{on_text}"), &bytes);
            let black = ui.global::<Redacting>();
            if what == "tab" {
                let file = folder.0.join("other.pdf");
                std::fs::write(&file, &bytes).unwrap();
                tabs.open(file);
                settle(ui.window());
                tabs.select(0);
                settle(ui.window());
                ui.set_zoom(1.);
                ui.invoke_run_command("redact".into());
            }
            ui.set_single_page_mode(what == "page");
            settle(ui.window());
            assert_eq!(ui.global::<Markup>().get_tool(), 5, "{what}");
            let (x, y) = line_at(&ui, LINES[0]);
            let (from, to) = if on_text {
                ((x - 10., y), (x + 100., y + 5.))
            } else {
                ((x + 50., y + 60.), (x + 150., y + 160.))
            };
            ui.window()
                .dispatch_event(WindowEvent::WindowActiveChanged(true));
            hold(&ui, from);
            move_to(&ui, to);
            assert_eq!(chosen(&ui)[0], usize::from(on_text), "{what}");
            match what {
                "tab" => tabs.select(1),
                "turn" => ui.set_rotation(90),
                "page" => key(ui.window(), Key::PageDown),
                _ => ui
                    .window()
                    .dispatch_event(WindowEvent::WindowActiveChanged(false)),
            }
            let_go(&ui, to);
            settle(ui.window());
            let none = (vec![0; 6], 0);
            assert_eq!((chosen(&ui), black.get_count()), none, "{what} {on_text}");
            if what == "tab" {
                tabs.select(0);
                settle(ui.window());
                assert_eq!((chosen(&ui), black.get_count()), none, "the first file");
            }
            let _ = ui.hide();
        });
    }
}

#[test]
fn a_search_result_that_comes_during_a_drag_marks_nothing() {
    on_ui_thread(|| {
        let (ui, _tabs, _folder, (x, y)) = dragging("late", &pages(&LINES));
        let black = ui.global::<Redacting>();
        ui.invoke_find("line e".into(), false);
        hold(&ui, (x - 10., y));
        move_to(&ui, (x + 100., y + 5.));
        assert_eq!(chosen(&ui)[0], 1);
        assert_eq!(ui.get_scroll_y(), 0., "the result is not here yet");
        wait_until("the result", || {
            settle(ui.window());
            ui.get_scroll_y() < -900.
        });
        // Only the result shows, on page five.
        assert_eq!(chosen(&ui), [0, 0, 0, 0, 1, 0]);
        move_to(&ui, (x + 100., y + 8.));
        let_go(&ui, (x + 100., y + 8.));
        settle(ui.window());
        assert_eq!(black.get_count(), 0);
        assert_eq!(chosen(&ui), [0, 0, 0, 0, 1, 0]);
    });
}

#[test]
fn page_down_takes_the_tool_along_to_the_pointer() {
    on_ui_thread(|| {
        let (ui, _tabs, _folder, (x, y)) = dragging("keys", &pages(&LINES));
        let at = (x + 100., y + 10.);
        hold(&ui, (x - 10., y));
        move_to(&ui, at);
        for _ in 0..2 {
            key(ui.window(), Key::PageDown);
            settle(ui.window());
        }
        assert_eq!(chosen(&ui), [1, 1, 1, 0, 0, 0]);
        let_go(&ui, at);
        let black = ui.global::<Redacting>();
        let marked: Vec<_> = (0..6)
            .map(|p| black.invoke_boxes(p, 0).row_count())
            .collect();
        assert_eq!(marked, [1, 1, 1, 0, 0, 0]);
    });
}

/// Undo takes back a highlight, or a title, which leaves the pages as they are.
#[test]
fn undo_during_a_drag_drops_it() {
    for title in [false, true] {
        on_ui_thread(move || {
            let (ui, _tabs, _folder) = window(&format!("undo-{title}"), false, &pages(&LINES));
            ui.set_zoom(1.);
            let marks = ui.global::<Markup>();
            if title {
                let titles = ui.global::<Bookmarks>();
                // It keeps the name it comes with. Another name would be a second step to undo.
                titles.invoke_add(0, 0.);
                titles.invoke_settle(true);
            }
            marks.invoke_press(1);
            let (x, y) = line_at(&ui, LINES[0]);
            let end = (x + 100., y + 5.);
            if !title {
                hold(&ui, (x - 10., y));
                move_to(&ui, end);
                let_go(&ui, end);
                assert_eq!(marks.get_cards().row_count(), 1);
            }
            assert_eq!(marks.get_tool(), 1);
            assert!(ui.get_dirty());
            hold(&ui, (x - 10., y));
            move_to(&ui, end);
            assert_eq!(chosen(&ui)[0], 1);
            let text: slint::SharedString = Key::Control.into();
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            key(ui.window(), 'z');
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
            assert!(!ui.get_dirty(), "not undone, title {title}");
            assert_eq!(chosen(&ui), [0; 6]);
            let_go(&ui, end);
            assert_eq!(marks.get_cards().row_count(), 0);
            let _ = ui.hide();
        });
    }
}

#[test]
fn a_scrolled_drag_blacks_out_the_lines_it_shows() {
    on_ui_thread(|| {
        let (ui, _tabs, _folder, (x, y)) = dragging("scrolled", &pages(&LINES));
        let black = ui.global::<Redacting>();
        let at = (x + 100., y + 10.);
        hold(&ui, (x - 10., y));
        move_to(&ui, at);
        wheel(&ui, at, -212., 3);
        assert_eq!(chosen(&ui), [1, 1, 1, 0, 0, 0]);
        let shown: Vec<_> = (0..6).map(|p| ui.invoke_highlights(p, 0)).collect();
        let_go(&ui, at);
        settle(ui.window());
        for (page, shown) in shown.iter().enumerate() {
            let boxes = black.invoke_boxes(page as i32, 0);
            assert_eq!(boxes.row_count(), shown.row_count(), "page {page}");
            for (a, b) in boxes.iter().zip(shown.iter()) {
                let middle = (a.y + a.h / 2., b.y + b.h / 2.);
                assert!((middle.0 - middle.1).abs() < 6., "page {page}: {middle:?}");
                assert!(
                    (a.x - b.x).abs() < 6. && (a.w - b.w).abs() < 12.,
                    "page {page}"
                );
            }
        }
    });
}
