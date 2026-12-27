// SPDX-License-Identifier: MPL-2.0
//! One page or two side by side, fitted to the width or whole, through the real window.
mod common;

use common::{click, key, on_ui_thread, picture, sample_book, settle};
use i_slint_core::{
    accessibility::AccessibleStringProperty,
    items::{ComplexText, ItemRc, TextWrap},
    lengths::{LogicalLength, LogicalRect},
    window::WindowInner,
};
use slint::{platform::Key, ComponentHandle, LogicalSize};
use std::{ops::ControlFlow, path::PathBuf};
use wathaeq_slint::{PageLayout, ViewerWindow};

const FROM_RIGHT: &str = "/ViewerPreferences << /Direction /R2L >> /PageLayout /TwoPageRight";

fn open(pages: usize, asks: &str) -> ViewerWindow {
    let (ui, _) = common::window(sample_book::bytes(false, pages, asks), "Book.pdf", false);
    settle(ui.window());
    ui.invoke_focus_viewer();
    settle(ui.window());
    ui
}

/// Left, top, width and height of a page on the screen. Thumbnails are smaller.
fn sheet(ui: &ViewerWindow, page: usize) -> Option<(f32, f32, f32, f32)> {
    let label = format!("Page {page}");
    let mut best: Option<(f32, f32, f32, f32)> = None;
    ItemRc::new_root(WindowInner::from_pub(ui.window()).component()).visit_descendants(|item| {
        let named = item
            .accessible_string_property(AccessibleStringProperty::Label)
            .and_then(|l| {
                l.strip_prefix(&label)
                    .map(|rest| rest.is_empty() || rest.starts_with(','))
            })
            .unwrap_or(false);
        if named && item.is_visible() {
            let g = item.geometry();
            let at = item.map_to_native_window(g.origin);
            if best.is_none_or(|b| b.2 < g.width()) {
                best = Some((at.x, at.y, g.width(), g.height()));
            }
        }
        ControlFlow::<()>::Continue(())
    });
    best
}

fn ctrl(ui: &ViewerWindow, text: &str) {
    use slint::platform::WindowEvent;
    let control: slint::SharedString = Key::Control.into();
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: control.clone(),
    });
    key(ui.window(), text);
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: control });
    settle(ui.window());
}

#[test]
fn two_pages_share_a_row_and_turn_together() {
    on_ui_thread(|| {
        let ui = open(5, "");
        let one = sheet(&ui, 1).unwrap();
        ctrl(&ui, "2");
        let layout = ui.global::<PageLayout>();
        assert!(layout.get_two() && !layout.get_cover() && !layout.get_from_right());
        let (left, right) = (sheet(&ui, 1).unwrap(), sheet(&ui, 2).unwrap());
        assert!(left.2 < one.2, "both fit in the width");
        assert_eq!(left.1, right.1);
        assert!(
            (right.0 - left.0 - left.2 - 4.).abs() < 1.,
            "{left:?} {right:?}"
        );

        // Whole rows go by, and the last one holds a single page.
        for expected in [3, 5, 5] {
            key(ui.window(), Key::PageDown);
            settle(ui.window());
            assert_eq!(ui.get_current_page(), expected);
        }
        let last = sheet(&ui, 5).unwrap();
        assert!((last.0 - left.0).abs() < 1., "{last:?}");
        key(ui.window(), Key::PageUp);
        settle(ui.window());
        assert_eq!(ui.get_current_page(), 3);

        // Back to one page in a row, at the same page.
        ctrl(&ui, "2");
        assert_eq!(ui.get_current_page(), 3);
        assert_eq!(sheet(&ui, 3).unwrap().2, one.2);
        let _ = ui.hide();
    });
}

#[test]
fn an_arabic_book_opens_with_its_first_page_on_the_right() {
    on_ui_thread(|| {
        let ui = open(4, "/ViewerPreferences << /Direction /R2L >>");
        ctrl(&ui, "2");
        assert!(ui.global::<PageLayout>().get_from_right());
        assert!(sheet(&ui, 1).unwrap().0 > sheet(&ui, 2).unwrap().0);
        let _ = ui.hide();

        // A cover stands alone, on the side where the book opens.
        let ui = open(4, FROM_RIGHT);
        ctrl(&ui, "2");
        assert!(ui.global::<PageLayout>().get_cover());
        ctrl(&ui, "9");
        let cover = sheet(&ui, 1).unwrap();
        key(ui.window(), Key::PageDown);
        settle(ui.window());
        assert_eq!(ui.get_current_page(), 2);
        let (second, third) = (sheet(&ui, 2).unwrap(), sheet(&ui, 3).unwrap());
        assert!(
            second.0 > third.0 && cover.0 == third.0,
            "{cover:?} {third:?}"
        );
        let _ = ui.hide();
    });
}

#[test]
fn a_whole_page_fits_the_window() {
    on_ui_thread(|| {
        let ui = open(3, "");
        assert!(sheet(&ui, 1).unwrap().3 > 900.);
        ctrl(&ui, "9");
        for page in 1..=3 {
            let (_, top, _, tall) = sheet(&ui, page).unwrap();
            assert!(top > 0. && top + tall < 900., "page {page}: {top} {tall}");
            key(ui.window(), Key::PageDown);
            settle(ui.window());
        }
        // Zooming in from there keeps working, and so does the width.
        let whole = sheet(&ui, 3).unwrap().2;
        ctrl(&ui, "=");
        assert!(ui.get_zoom() > 0.);
        assert!(sheet(&ui, 3).unwrap().2 > whole);
        ctrl(&ui, "0");
        assert_eq!(ui.get_zoom(), 0.);
        let _ = ui.hide();
    });
}

#[test]
fn the_menu_works_with_the_keyboard() {
    on_ui_thread(|| {
        let ui = open(3, "");
        let layout = ui.global::<PageLayout>();
        click(ui.window(), "Page layout");
        settle(ui.window());
        // Down to "Two pages side by side", then to "First page alone".
        for _ in 0..3 {
            key(ui.window(), Key::DownArrow);
        }
        key(ui.window(), " ");
        settle(ui.window());
        assert!(layout.get_two());
        key(ui.window(), Key::DownArrow);
        key(ui.window(), " ");
        settle(ui.window());
        assert!(layout.get_cover());
        key(ui.window(), Key::Escape);
        settle(ui.window());
        // The page has the keyboard again.
        key(ui.window(), Key::End);
        settle(ui.window());
        assert_eq!(ui.get_current_page(), 3);
        let _ = ui.hide();
    });
}

/// `retina-{ar,en}-two{,-menu}-{dark,light}.png`, made on CI beside the other pictures.
#[test]
#[ignore = "writes pictures to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    on_ui_thread(move || {
        for (lang, rtl) in [("ar", true), ("en", false)] {
            let asks = if rtl {
                FROM_RIGHT
            } else {
                "/PageLayout /TwoPageRight"
            };
            let title = if rtl {
                "فن الخط.pdf"
            } else {
                "Calligraphy.pdf"
            };
            let (ui, _) = common::window(sample_book::bytes(rtl, 6, asks), title, rtl);
            settle(ui.window());
            ui.invoke_focus_viewer();
            ctrl(&ui, "2");
            ctrl(&ui, "9");
            ui.invoke_jump(1, 0.);
            let paper = ui.global::<wathaeq_slint::PageView>();
            paper.on_remember(|_| {});
            for part in ["", "-menu"] {
                for (theme, dark) in [("dark", true), ("light", false)] {
                    ui.set_dark(dark);
                    paper.set_choice(if dark { 1 } else { -1 });
                    let name = format!("retina-{lang}-two{part}-{theme}.png");
                    picture(&ui, &dir.join(name));
                }
                let button = if rtl {
                    "تخطيط الصفحات"
                } else {
                    "Page layout"
                };
                if part.is_empty() {
                    click(ui.window(), button);
                }
            }
            let _ = ui.hide();
        }
    });
}

/// The lowest text like this, and where it is in the window.
fn lowest(ui: &ViewerWindow, wanted: impl Fn(&str) -> bool) -> (ItemRc, LogicalRect) {
    let mut found: Option<(ItemRc, LogicalRect)> = None;
    ItemRc::new_root(WindowInner::from_pub(ui.window()).component()).visit_descendants(|item| {
        let label = item.accessible_string_property(AccessibleStringProperty::Label);
        if label.is_some_and(|l| wanted(&l)) && item.is_visible() {
            let g = item.geometry();
            let at = LogicalRect::new(item.map_to_native_window(g.origin), g.size);
            if found.as_ref().is_none_or(|(_, b)| b.origin.y < at.origin.y) {
                found = Some((item.clone(), at));
            }
        }
        ControlFlow::<()>::Continue(())
    });
    found.unwrap()
}

/// The smallest window still shows all of a long line at the bottom.
#[test]
fn a_long_line_at_the_bottom_is_shown_whole() {
    let long = [
        "Saved (compact): Agreement about the new building, second draft.pdf Part of it couldn't be \
         read, so it may also contain content from other pages or from deleted ones.",
        "حُفظ الملف (compact): عقد المبنى الجديد، المسودة الثانية بعد المراجعة.pdf تعذّرت قراءة جزء منه، \
         لذلك قد يبقى فيه محتوى من صفحات أخرى أو من صفحات محذوفة.",
    ];
    on_ui_thread(move || {
        for (rtl, line) in [(false, long[0]), (true, long[1])] {
            let (ui, _) = common::window(sample_book::bytes(rtl, 2, ""), "Book.pdf", rtl);
            let (width, height) = (640., 420.);
            ui.window().set_size(LogicalSize::new(width, height));
            settle(ui.window());
            ui.set_status(line.into());
            settle(ui.window());
            let (item, at) = lowest(&ui, |l| l == line);
            let text = item.downcast::<ComplexText>().unwrap();
            let adapter = WindowInner::from_pub(ui.window()).window_adapter();
            let size = |max: Option<f32>, wrap| {
                let max = max.map(LogicalLength::new);
                adapter
                    .renderer()
                    .text_size(text.as_pin_ref(), &item, max, wrap)
            };
            let one = size(None, TextWrap::NoWrap);
            let all = size(Some(at.width()), TextWrap::WordWrap);
            // It needs more than one line, and has the room.
            assert!(
                one.width > at.width() && all.height > one.height,
                "{one:?} {all:?}"
            );
            assert!(all.height <= at.height(), "{all:?} {at:?}");
            assert!(at.min_x() >= 0. && at.max_x() <= width, "{at:?}");
            assert!(at.min_y() >= 0. && at.max_y() <= height, "{at:?}");
            let (_, zoom) = lowest(&ui, |l| l.ends_with('%'));
            assert!(zoom.min_y() > height - 60., "{zoom:?}");
            assert!(!zoom.intersects(&at), "{zoom:?} {at:?}");
            // Fitting the whole page follows the bar, and the bar does not follow the zoom.
            let mut seen = Vec::new();
            for command in ["fit-page", "zoom-in", "zoom-in", "fit-page"] {
                ui.invoke_run_command(command.into());
                settle(ui.window());
                let shown = || {
                    let (item, _) = lowest(&ui, |l| l.ends_with('%'));
                    item.accessible_string_property(AccessibleStringProperty::Label)
                };
                let zoom = shown();
                for _ in 0..3 {
                    settle(ui.window());
                    assert_eq!(shown(), zoom);
                    assert_eq!(lowest(&ui, |l| l == line).1, at);
                }
                seen.push(zoom);
            }
            assert!(seen[0] == seen[3] && seen[0] != seen[2], "{seen:?}");
            // The width of a text counts the space where a line ends, which may hang over the edge
            // and shows nothing. So measure each line, with and without it.
            let width_of = |part: &str| {
                ui.set_status(part.into());
                size(None, TextWrap::NoWrap).width
            };
            let mut lines = vec![String::new()];
            for word in line.split_inclusive(' ') {
                let last = lines.last_mut().unwrap();
                let longer = format!("{last}{word}");
                if last.is_empty() || width_of(longer.trim_end()) <= at.width() {
                    *last = longer;
                } else {
                    lines.push(word.into());
                }
            }
            let widest = lines.iter().map(|l| width_of(l)).fold(0., f32::max);
            assert!(
                (widest - all.width).abs() < 0.5,
                "{widest} {all:?} {lines:?}"
            );
            for line in &lines {
                let shown = width_of(line.trim_end());
                assert!(shown <= at.width(), "{shown} {at:?} {line:?}");
            }
            // A short one takes the usual height again.
            ui.set_status("Saved".into());
            settle(ui.window());
            assert!(lowest(&ui, |l| l == "Saved").1.height() < all.height);
            let _ = ui.hide();
        }
    });
}

#[test]
fn presentation_fits_one_page_and_escape_restores_the_reader() {
    on_ui_thread(|| {
        let ui = open(5, "");
        ctrl(&ui, "2");
        let window = ui.window();
        let zoom = ui.get_zoom();
        key(window, Key::F5);
        settle(window);
        assert!(ui.get_presenting() && window.is_fullscreen());
        assert!(sheet(&ui, 2).is_none());
        let (_, bounds) = lowest(&ui, |s| s == "Page 1 of 5");
        assert!(bounds.origin.x > 0. && bounds.origin.y.abs() < 1.);
        assert!((bounds.height() - 900.).abs() < 1.);
        common::tap(window, (32., 48.));
        assert_eq!(ui.get_current_page(), 2);
        key(window, " ");
        assert_eq!(ui.get_current_page(), 3);
        use slint::platform::WindowEvent;
        window.dispatch_event(WindowEvent::KeyPressed {
            text: Key::Shift.into(),
        });
        key(window, " ");
        window.dispatch_event(WindowEvent::KeyReleased {
            text: Key::Shift.into(),
        });
        assert_eq!(ui.get_current_page(), 2);
        for (button, page) in [
            (Key::PageDown, 3),
            (Key::PageUp, 2),
            (Key::UpArrow, 1),
            (Key::Home, 1),
            (Key::DownArrow, 2),
            (Key::End, 5),
            (Key::PageDown, 5),
            (Key::Home, 1),
            (Key::PageUp, 1),
        ] {
            key(window, button);
            assert_eq!(ui.get_current_page(), page);
        }
        key(window, "b");
        settle(window);
        assert!(common::find(window, "Page 1 of 5").is_none());
        key(window, Key::Escape);
        settle(window);
        assert!(!ui.get_presenting() && !window.is_fullscreen());
        assert!(ui.get_viewer_has_focus());
        assert!(ui.global::<PageLayout>().get_two());
        assert_eq!(ui.get_zoom(), zoom);
        assert!(sheet(&ui, 2).is_some());
        key(window, Key::PageDown);
        settle(window);
        assert_eq!(ui.get_current_page(), 3);
        let _ = ui.hide();
    });
}

#[test]
fn horizontal_arrows_follow_the_book_and_live_page_names_follow_the_interface() {
    on_ui_thread(|| {
        for (arabic, prefs, from_right) in [
            (false, "", false),
            (true, "", true),
            (false, FROM_RIGHT, true),
            (true, "/ViewerPreferences << /Direction /L2R >>", false),
        ] {
            let rtl = !from_right;
            // The illustrated book uses shaped glyph IDs without a ToUnicode map.
            // For text inference use the same Unicode samples as the core reading tests.
            let book = if prefs.is_empty() {
                let lang = if arabic { "ar" } else { "en" };
                let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join(format!("../docs/samples/agreement-{lang}.pdf"));
                let mut session =
                    wathaeq_slint::Session::open(std::fs::read(path).unwrap()).unwrap();
                session.organize_insert_blank().unwrap();
                session.organize_insert_blank().unwrap();
                session.sync_live_document().unwrap();
                session
            } else {
                wathaeq_slint::Session::open(sample_book::bytes(arabic, 3, prefs)).unwrap()
            };
            assert_eq!(
                book.document().reads_from_right(),
                from_right,
                "arabic={arabic}, prefs={prefs:?}"
            );
            let (ui, _) = common::window_of(book, rtl);
            ui.set_dark(rtl);
            ui.invoke_focus_viewer();
            settle(ui.window());
            ctrl(&ui, "l");
            assert!(ui.get_presenting());
            let (next, previous) = if from_right {
                (Key::LeftArrow, Key::RightArrow)
            } else {
                (Key::RightArrow, Key::LeftArrow)
            };
            for (button, expected) in [(next, 2), (previous, 1)] {
                key(ui.window(), button);
                settle(ui.window());
                assert_eq!(
                    ui.get_current_page(),
                    expected,
                    "arabic={arabic}, prefs={prefs:?}, rtl={rtl}"
                );
                let name = if rtl {
                    format!("الصفحة {expected} من 3")
                } else {
                    format!("Page {expected} of 3")
                };
                let (image, _) = lowest(&ui, |label| label == name);
                assert!(image
                    .accessible_string_property(AccessibleStringProperty::LiveRegion)
                    .is_some_and(|s| s.eq_ignore_ascii_case("polite")));
            }
            key(ui.window(), Key::Escape);
            assert!(!ui.get_presenting());
            let _ = ui.hide();
        }
    });
}
