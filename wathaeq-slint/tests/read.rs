// SPDX-License-Identifier: MPL-2.0
//! What a screen reader finds on the pages, through the real window.
mod common;

#[path = "../../vendor/accesskit_winit/src/page_language.rs"]
mod page_language;

use common::{click, find, key, on_ui_thread, settle, wait_until};
use i_slint_core::{
    accessibility::{accessible_descendents, AccessibleStringProperty},
    items::{AccessibleRole, ItemRc},
    window::WindowInner,
};
use pdf_writer::{Content, Finish, Name, Pdf, Rect, Ref, Str, TextStr};
use slint::{
    platform::{Key, WindowEvent},
    ComponentHandle, Model, SharedString,
};
use std::{cell::RefCell, rc::Rc};
use wathaeq_core::{Allowed, EditSession, Limits, Protection, SaveMode};
use wathaeq_slint::{Forms, PageTools, ReadAloud, ViewerWindow};

/// Pages of lines from top to bottom. Text that is not English is written as `/ActualText`.
fn pdf(pages: &[&[&str]]) -> Vec<u8> {
    let mut pdf = Pdf::new();
    let (catalog, tree, font) = (Ref::new(1), Ref::new(2), Ref::new(3));
    let page = |i: usize| Ref::new(4 + 2 * i as i32);
    pdf.catalog(catalog).pages(tree);
    pdf.pages(tree)
        .kids((0..pages.len()).map(page))
        .count(pages.len() as i32);
    pdf.type1_font(font).base_font(Name(b"Helvetica"));
    for (i, lines) in pages.iter().enumerate() {
        let content = Ref::new(5 + 2 * i as i32);
        let mut p = pdf.page(page(i));
        p.media_box(Rect::new(0.0, 0.0, 400.0, 500.0));
        p.parent(tree);
        p.contents(content);
        p.resources().fonts().pair(Name(b"F1"), font);
        p.finish();
        let mut c = Content::new();
        for (n, line) in lines.iter().enumerate() {
            c.begin_text();
            c.set_font(Name(b"F1"), 14.0);
            c.next_line(30.0, 450.0 - 30.0 * n as f32);
            if line.is_ascii() {
                c.show(Str(line.as_bytes()));
            } else {
                let mut mark = c.begin_marked_content_with_properties(Name(b"Span"));
                mark.properties().pair(Name(b"ActualText"), TextStr(line));
                mark.finish();
                c.show(Str(b"arabic"));
                c.end_marked_content();
            }
            c.end_text();
        }
        pdf.stream(content, &c.finish());
    }
    pdf.finish()
}

/// One page with "Name" on it, and these objects (numbered from 10) as its annotations. The first
/// one is a form field.
fn with_annotations(annotations: &[&str], streams: &[(i32, &str)]) -> Vec<u8> {
    let kids: Vec<String> = (0..annotations.len()).map(|i| format!("{} 0 R", 10 + i)).collect();
    let text = |s: &str| format!("<< /Length {} >>\nstream\n{s}\nendstream", s.len());
    let font = "/Font << /F1 5 0 R >>";
    let mut objects = vec![
        (1, "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [10 0 R] \
             /DR << /Font << /F1 5 0 R >> >> /DA (/F1 12 Tf 0 g) >> >>".to_string()),
        (2, "<< /Type /Pages /Kids [3 0 R 6 0 R 7 0 R 8 0 R 9 0 R] /Count 5 >>".to_string()),
        (3, format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 500] /Contents 4 0 R \
             /Resources << {font} >> /Annots [{}] >>", kids.join(" "))),
        (4, text("BT /F1 14 Tf 30 450 Td (Name and terms) Tj ET")),
        (5, "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string()),
    ];
    let empty = "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 500] >>";
    objects.extend((6..10).map(|n| (n, empty.to_string())));
    objects.extend((10..).zip(annotations.iter().map(|a| a.to_string())));
    for (number, content) in streams {
        let form = format!(
            "<< /Type /XObject /Subtype /Form /BBox [0 0 200 20] /Resources << {font} >> /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        );
        objects.push((*number, form));
    }
    objects.sort();
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut places = vec![None; objects.last().unwrap().0 as usize + 1];
    for (number, object) in &objects {
        places[*number as usize] = Some(out.len());
        out.extend(format!("{number} 0 obj\n{object}\nendobj\n").bytes());
    }
    let table = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", places.len()).bytes());
    for place in &places[1..] {
        let row = place.map_or("0000000000 65535 f \n".into(), |p| format!("{p:010} 00000 n \n"));
        out.extend(row.bytes());
    }
    let size = places.len();
    out.extend(
        format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{table}\n%%EOF\n").bytes(),
    );
    out
}

/// What has the keyboard.
fn focused(ui: &ViewerWindow) -> String {
    let item = WindowInner::from_pub(ui.window()).focus_item.borrow().upgrade();
    let mut item = item.and_then(|i| i.parent_item(i_slint_core::item_tree::ParentItemTraversalMode::StopAtPopups));
    while let Some(at) = item {
        if let Some(name) = at.accessible_string_property(AccessibleStringProperty::Label) {
            if !name.is_empty() {
                return name.to_string();
            }
        }
        item = at.parent_item(i_slint_core::item_tree::ParentItemTraversalMode::StopAtPopups);
    }
    String::new()
}

/// Press Tab until `name` has the keyboard.
fn reach(ui: &ViewerWindow, name: &str) {
    for _ in 0..80 {
        if focused(ui) == name {
            return;
        }
        key(ui.window(), Key::Tab);
        settle(ui.window());
    }
    panic!("{name} is never reached");
}

/// Hold a key until it repeats.
fn hold(ui: &ViewerWindow, text: impl Into<SharedString>) {
    let text = text.into();
    ui.window().dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    settle(ui.window());
    for _ in 0..3 {
        ui.window().dispatch_event(WindowEvent::KeyPressRepeated { text: text.clone() });
        settle(ui.window());
    }
    ui.window().dispatch_event(WindowEvent::KeyReleased { text });
    settle(ui.window());
}

const LINKS: [&str; 2] = [
    "<< /Type /Annot /Subtype /Link /Rect [100 440 200 470] \
     /A << /S /URI /URI (https://example.com/terms?a=1) >> >>",
    "<< /Type /Annot /Subtype /Link /Rect [30 400 200 420] \
     /A << /S /URI /URI (https://example.org/) >> >>",
];
const WEB: &str = "Link: terms, example.com";

/// Wait for the words of the first link. The page is read in the background, and until then the
/// link has only the name of its site.
fn words_known(ui: &ViewerWindow) {
    let read = ui.global::<ReadAloud>();
    wait_until(WEB, || read.invoke_link_name(0, 0, false, 0) == WEB);
}

/// Every text and picture in the order a screen reader goes through them.
fn heard(ui: &ViewerWindow) -> Vec<(bool, String, f32)> {
    fn walk(item: &ItemRc, out: &mut Vec<(bool, String, f32)>) {
        for child in accessible_descendents(item) {
            let role = child.accessible_role();
            if matches!(role, AccessibleRole::Text | AccessibleRole::Image) && child.is_visible() {
                let name = child
                    .accessible_string_property(AccessibleStringProperty::Label)
                    .unwrap_or_default();
                let y = child.map_to_native_window(child.geometry().origin).y;
                out.push((role == AccessibleRole::Text, name.to_string(), y));
            }
            walk(&child, out);
        }
    }
    let mut out = Vec::new();
    let window = WindowInner::from_pub(ui.window());
    // Slint does this as well before it tells a screen reader what is in the window.
    window.ensure_tree_instantiated();
    let root = ItemRc::new_root(window.component());
    walk(&root, &mut out);
    out
}

/// From the first page's name on, once `last` can be read.
fn pages(ui: &ViewerWindow, first: &str, last: &str) -> Vec<(bool, String, f32)> {
    let mut all = Vec::new();
    wait_until(last, || {
        all = heard(ui);
        all.iter().any(|(_, name, _)| name == last)
    });
    let at = all.iter().position(|(_, name, _)| name == first).unwrap();
    all.split_off(at)
}

fn names(all: &[(bool, String, f32)]) -> Vec<&str> {
    all.iter().map(|(_, name, _)| name.as_str()).collect()
}

#[test]
fn a_screen_reader_gets_the_lines_of_a_page_in_reading_order() {
    on_ui_thread(|| {
        let text: &[&str] = &["Annual report", "المجموع النهائي", "Signed in Riyadh"];
        for (rtl, page) in [(false, "Page 1"), (true, "صفحة 1")] {
            let (ui, _) = common::window(pdf(&[text]), "Report.pdf", rtl);
            settle(ui.window());
            let all = pages(&ui, page, text[2]);
            assert_eq!(names(&all[..4]), [page, text[0], text[1], text[2]]);
            assert!(!all[0].0 && all[1..4].iter().all(|line| line.0));
            // Each line is where it is on the page.
            assert!(all[0].2 < all[1].2 && all[1].2 < all[2].2 && all[2].2 < all[3].2);
        }
    });
}

#[test]
fn page_languages_reach_accesskit_in_either_interface_language() {
    fn collect(item: &ItemRc, lines: &mut Vec<(String, String)>) {
        for child in accessible_descendents(item) {
            if child.accessible_role() == AccessibleRole::Text && child.is_visible() {
                if let Some(id) = child.accessible_string_property(AccessibleStringProperty::Id) {
                    let mut node = accesskit::Node::new(accesskit::Role::Label);
                    node.set_author_id(id.to_string());
                    let label = child
                        .accessible_string_property(AccessibleStringProperty::Label)
                        .unwrap_or_default();
                    node.set_value(label.to_string());
                    page_language::apply(&mut node);
                    if let Some(language) = node.language() {
                        lines.push((node.value().unwrap().to_owned(), language.to_owned()));
                    }
                }
            }
            collect(&child, lines);
        }
    }

    on_ui_thread(|| {
        let text = ["Annual report", "المجموع النهائي", "123", "Signed"];
        for (rtl, page) in [(false, "Page 1"), (true, "صفحة 1")] {
            let (ui, _) = common::window(pdf(&[&text]), "Report.pdf", rtl);
            settle(ui.window());
            pages(&ui, page, "Signed");
            let mut lines = Vec::new();
            collect(
                &ItemRc::new_root(WindowInner::from_pub(ui.window()).component()),
                &mut lines,
            );
            assert_eq!(
                lines,
                [
                    (text[0].to_owned(), "en".to_owned()),
                    (text[1].to_owned(), "ar".to_owned()),
                    (text[3].to_owned(), "en".to_owned()),
                ]
            );
        }
    });
}

#[test]
fn language_bridge_leaves_other_nodes_alone() {
    use accesskit::{Node, Role};
    for (role, id) in [
        (Role::Button, "wathaeq-line-ar-0-0"),
        (Role::Label, "other-en"),
        (Role::Label, "wathaeq-line-xx-0-0"),
    ] {
        let mut node = Node::new(role);
        node.set_author_id(id);
        page_language::apply(&mut node);
        assert_eq!(node.language(), None);
    }
    let mut node = Node::new(Role::Label);
    node.set_author_id("wathaeq-line-en-0-0");
    node.set_language("fr");
    page_language::apply(&mut node);
    assert_eq!(node.language(), Some("fr"));
}

/// NVDA starts with what has the keyboard. Without a role and a name of its own that was only the
/// window, and its keys did not reach the page.
#[test]
fn the_keyboard_starts_on_the_document_and_not_on_the_window() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, _) = common::window(pdf(&[&["Agreement"]]), "Agreement.pdf", rtl);
            settle(ui.window());
            let starts = || {
                let item = WindowInner::from_pub(ui.window())
                    .focus_item
                    .borrow()
                    .upgrade();
                let item = item.expect("something has the keyboard");
                let name = item.accessible_string_property(AccessibleStringProperty::Label);
                assert_eq!(item.accessible_role(), AccessibleRole::Groupbox);
                assert_eq!(name.unwrap_or_default(), "Agreement.pdf");
            };
            starts();
            // The same after the person was in another window.
            for active in [false, true] {
                ui.window()
                    .dispatch_event(WindowEvent::WindowActiveChanged(active));
                settle(ui.window());
            }
            starts();
        }
    });
}

#[test]
fn a_page_without_text_says_so() {
    on_ui_thread(|| {
        for (rtl, says) in [(false, "Page 1, no text"), (true, "صفحة 1، لا نص فيها")] {
            let (ui, _) = common::window(pdf(&[&[]]), "Scan.pdf", rtl);
            settle(ui.window());
            pages(&ui, says, says);
        }
    });
}

#[test]
fn only_the_pages_in_view_are_read_and_only_for_a_screen_reader() {
    on_ui_thread(|| {
        let lines: Vec<[String; 2]> = (1..=300)
            .map(|n| [format!("Heading {n}"), format!("Body {n}")])
            .collect();
        let lines: Vec<[&str; 2]> = lines.iter().map(|l| [&*l[0], &*l[1]]).collect();
        let all: Vec<&[&str]> = lines.iter().map(|l| &l[..]).collect();
        let (ui, _) = common::window(pdf(&all), "Long.pdf", false);

        // Selecting reads the page, but nobody has asked for its lines.
        ui.invoke_select_all(0);
        let read = |page| ui.global::<ReadAloud>().invoke_lines(page, false, 0).row_count();
        assert_eq!(read(0), 0);

        settle(ui.window());
        pages(&ui, "Page 1", "Body 1");
        assert_eq!(read(0), 2);
        assert_eq!(read(200), 0);

        ui.invoke_jump(200, 0.0);
        settle(ui.window());
        let there = pages(&ui, "Page 201", "Body 201");
        assert_eq!(names(&there[..3]), ["Page 201", "Heading 201", "Body 201"]);
        let headings = heard(&ui)
            .iter()
            .filter(|(_, name, _)| name.starts_with("Heading "))
            .count();
        assert!(headings < 10, "{headings} pages were read");
        assert_eq!(read(100), 0);
    });
}

#[test]
fn lines_scrolled_out_of_view_can_be_read_too() {
    on_ui_thread(|| {
        let lines: Vec<String> = (1..=14).map(|n| format!("Line {n} of the page")).collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let (ui, _) = common::window(pdf(&[&lines]), "Large.pdf", false);
        ui.set_zoom(4.);
        settle(ui.window());
        // At the start of the page, and then further down.
        for down in [0., 250.] {
            ui.invoke_jump(0, down);
            settle(ui.window());
            let all = pages(&ui, "Page 1", lines[13]);
            assert_eq!(names(&all[1..15]), lines);
            assert!(all[1].2 < all[14].2);
            assert!(all[14].2 < 900., "{all:?}");
        }
    });
}

#[test]
fn turning_the_page_keeps_its_text() {
    on_ui_thread(|| {
        let (ui, _) = common::window(pdf(&[&["First", "Second"]]), "Turn.pdf", false);
        // The whole page fits, so every line is at its own place.
        ui.set_zoom(-1.);
        settle(ui.window());
        let before = pages(&ui, "Page 1", "Second");
        ui.set_rotation(180);
        ui.invoke_rotate_changed(180);
        settle(ui.window());
        let after = pages(&ui, "Page 1", "Second");
        assert_eq!(names(&after[..3]), ["Page 1", "First", "Second"]);
        assert!(before[1].2 < before[2].2 && after[1].2 > after[2].2);
    });
}

#[test]
fn a_page_says_when_some_letters_are_not_known() {
    on_ui_thread(|| {
        let some = pdf(&[&["Header", "\u{1}\u{2}\u{3}"]]);
        for (rtl, says) in [
            (false, "Page 1, some of its text could not be read"),
            (true, "صفحة 1، تعذّرت قراءة بعض نصها"),
        ] {
            let (ui, _) = common::window(some.clone(), "Part.pdf", rtl);
            settle(ui.window());
            pages(&ui, says, says);
        }
        // A search on such a page says it as well.
        let session = |bytes| {
            wathaeq_slint::Session::open_with_limits(bytes, Limits::attachment(), "a".into())
        };
        let (_, _, status) = session(some).unwrap().find("total", false, false);
        assert_eq!(status, "No matches · some text could not be read");
        let (_, _, status) = session(pdf(&[&["Header"]])).unwrap().find("total", false, true);
        assert_eq!(status, "لا توجد نتائج");
    });
}

#[test]
fn a_line_stays_the_same_element_while_other_pages_are_read() {
    on_ui_thread(|| {
        let (ui, _) = common::window(pdf(&[&["One", "Two"], &["Three"]]), "Two.pdf", false);
        settle(ui.window());
        pages(&ui, "Page 1", "Two");
        let read = ui.global::<ReadAloud>();
        let before = read.invoke_lines(0, false, 0);
        read.set_version(read.get_version() + 1);
        settle(ui.window());
        assert!(before == read.invoke_lines(0, false, 0));
        // Another turn moves every line.
        ui.set_rotation(90);
        ui.invoke_rotate_changed(90);
        assert!(before != read.invoke_lines(0, false, 0));
    });
}

const NAME_FIELD: &str = "<< /Type /Annot /Subtype /Widget /FT /Tx /T (Full name) /V (Nora) \
    /DA (/F1 12 Tf 0 g) /Rect [30 380 230 400] /AP << /N 20 0 R >> >>";

#[test]
fn what_fields_and_comments_write_is_not_read_twice() {
    on_ui_thread(|| {
        let file = with_annotations(
            &[
                NAME_FIELD,
                "<< /Type /Annot /Subtype /FreeText /Contents (Please check) /DA (/F1 12 Tf 0 g) \
                 /Rect [30 300 230 320] /AP << /N 21 0 R >> >>",
                // A stamp is not in the list of text comments, so it stays.
                "<< /Type /Annot /Subtype /Stamp /Rect [30 200 230 220] /AP << /N 22 0 R >> >>",
            ],
            &[
                (20, "BT /F1 12 Tf 2 5 Td (Nora) Tj ET"),
                (21, "BT /F1 12 Tf 2 5 Td (Please check) Tj ET"),
                (22, "BT /F1 12 Tf 2 5 Td (APPROVED) Tj ET"),
            ],
        );
        let (ui, _) = common::window(file, "Form.pdf", false);
        settle(ui.window());
        assert!(ui.global::<Forms>().get_available());
        let all = pages(&ui, "Page 1", "APPROVED");
        assert_eq!(names(&all[..3]), ["Page 1", "Name and terms", "APPROVED"]);
        assert!(find(ui.window(), "Full name").is_some());
        // Without the form, the field's text is part of the page.
        let read = ui.global::<ReadAloud>();
        let lines = || {
            read.invoke_name(0, false, false, 0);
            let lines = read.invoke_lines(0, false, 0);
            lines.iter().map(|l| l.text.to_string()).collect::<Vec<_>>()
        };
        wait_until("lines with the field", || !lines().is_empty());
        assert_eq!(lines(), ["Name and terms", "Nora", "APPROVED"]);
    });
}

#[test]
fn links_are_named_reached_and_opened_with_the_keyboard() {
    on_ui_thread(|| {
        let file = with_annotations(
            &[
                "<< /Type /Annot /Subtype /Link /Rect [100 440 200 470] \
                 /A << /S /URI /URI (https://example.com/terms?a=1) >> >>",
                "<< /Type /Annot /Subtype /Link /Rect [30 100 200 120] /Dest [6 0 R /Fit] >>",
                "<< /Type /Annot /Subtype /Link /Rect [30 60 200 80] \
                 /A << /S /JavaScript /JS (app.alert\\(1\\)) >> >>",
            ],
            &[],
        );
        let (ui, _) = common::window(file, "Links.pdf", false);
        ui.invoke_focus_viewer();
        settle(ui.window());
        let read = ui.global::<ReadAloud>();
        // The one that runs a script is not offered.
        assert_eq!(read.invoke_links(0, 0).row_count(), 2);
        let web = "Link: terms, example.com";
        wait_until(web, || read.invoke_link_name(0, 0, false, 0) == web);
        assert_eq!(read.invoke_link_name(0, 1, false, 0), "Link: to page 2");
        assert_eq!(read.invoke_link_name(0, 0, true, 0), "رابط: terms، example.com");

        reach(&ui, web);
        key(ui.window(), Key::Return);
        settle(ui.window());
        assert_eq!(ui.get_pending_link_url(), "https://example.com/terms?a=1");
        let question = "Open external link: example.com (\u{2066}https://example.com/terms?a=1\u{2069})";
        assert!(find(ui.window(), question).is_some());
        // Enter now answers the question, and Escape leaves it.
        assert_eq!(focused(&ui), "Open");
        key(ui.window(), Key::Escape);
        settle(ui.window());
        assert_eq!(ui.get_pending_link_url(), "");

        reach(&ui, "Link: to page 2");
        key(ui.window(), Key::Return);
        settle(ui.window());
        assert_eq!(ui.get_current_page(), 2);

        // The question can be answered with the mouse too, so its bar has its height.
        read.invoke_open_link(0, 0);
        settle(ui.window());
        click(ui.window(), "Cancel");
        assert_eq!(ui.get_pending_link_url(), "");
    });
}

#[test]
fn a_long_address_can_expand_and_be_cancelled_in_either_language() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, _) = common::window(with_annotations(&LINKS, &[]), "Links.pdf", rtl);
            ui.window().set_size(slint::LogicalSize::new(640., 720.));
            let address = format!("https://example.com/{}?end=verify", "a".repeat(1600));
            ui.set_pending_link_url(address.as_str().into());
            settle(ui.window());
            click(ui.window(), if rtl { "عرض الكل" } else { "Show all" });
            settle(ui.window());
            assert!(find(ui.window(), if rtl { "عرض أقل" } else { "Show less" }).is_some());
            assert_eq!(ui.get_pending_link_url(), address.as_str());
            click(ui.window(), if rtl { "إلغاء" } else { "Cancel" });
            assert!(ui.get_pending_link_url().is_empty());
        }
    });
}

#[test]
fn holding_enter_on_a_link_is_no_answer_to_the_question() {
    on_ui_thread(|| {
        for text in [SharedString::from(Key::Return), " ".into()] {
            let (ui, _) = common::window(with_annotations(&LINKS, &[]), "Links.pdf", false);
            let opened = Rc::new(RefCell::new(Vec::new()));
            let log = Rc::clone(&opened);
            ui.on_confirm_link(move |url| log.borrow_mut().push(url.to_string()));
            ui.invoke_focus_viewer();
            settle(ui.window());
            words_known(&ui);
            reach(&ui, WEB);
            hold(&ui, text.clone());
            assert!(opened.borrow().is_empty());
            assert_eq!(ui.get_pending_link_url(), "https://example.com/terms?a=1");
            // Pressed again, it is one.
            assert_eq!(focused(&ui), "Open");
            key(ui.window(), text);
            assert_eq!(*opened.borrow(), ["https://example.com/terms?a=1"]);
        }
    });
}

#[test]
fn the_keyboard_goes_on_when_its_link_is_gone() {
    on_ui_thread(|| {
        let (ui, _) = common::window(with_annotations(&LINKS, &[]), "Links.pdf", false);
        ui.invoke_focus_viewer();
        settle(ui.window());
        words_known(&ui);
        reach(&ui, WEB);
        for page in [2, 3] {
            key(ui.window(), Key::PageDown);
            settle(ui.window());
            assert_eq!(ui.get_current_page(), page);
        }
        // The link is not in view, so Enter does not open it.
        assert_ne!(focused(&ui), WEB);
        key(ui.window(), Key::Return);
        settle(ui.window());
        assert_eq!(ui.get_pending_link_url(), "");

        key(ui.window(), Key::Home);
        settle(ui.window());
        reach(&ui, WEB);
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Control.into() });
        for turned in [90, 180] {
            key(ui.window(), "r");
            settle(ui.window());
            assert_eq!(ui.get_rotation(), turned);
        }
        ui.window().dispatch_event(WindowEvent::KeyReleased { text: Key::Control.into() });
    });
}

#[test]
fn the_view_stays_where_it_is_when_the_page_of_a_link_returns() {
    on_ui_thread(|| {
        let (ui, _) = common::window(with_annotations(&LINKS, &[]), "Links.pdf", false);
        ui.set_zoom(3.);
        ui.invoke_focus_viewer();
        ui.invoke_jump(0, 0.);
        settle(ui.window());
        let top = ui.get_scroll_y();
        let press = |to: Key| {
            key(ui.window(), to);
            settle(ui.window());
            ui.get_scroll_y()
        };
        // From the first page to the third.
        let down = || {
            assert_eq!(ui.get_current_page(), 1);
            let second = press(Key::PageDown);
            assert!(press(Key::PageDown) < second && second < top);
            assert_eq!(ui.get_current_page(), 3);
            second
        };
        words_known(&ui);
        reach(&ui, WEB);

        down();
        // The end of the first page, with the link above what is seen.
        ui.set_scroll_y(-1300.);
        settle(ui.window());
        settle(ui.window());
        assert!((ui.get_scroll_y() + 1300.).abs() < 1., "{}", ui.get_scroll_y());
        // Most of what is seen is the second page, so that is the current one.
        assert_eq!(ui.get_current_page(), 2);
        assert!((press(Key::Home) - top).abs() < 1., "{}", ui.get_scroll_y());

        let second = down();
        assert!((press(Key::PageUp) - second).abs() < 1., "{}", ui.get_scroll_y());
        assert!((press(Key::PageUp) - top).abs() < 1., "{}", ui.get_scroll_y());

        down();
        assert!((press(Key::Home) - top).abs() < 1., "{}", ui.get_scroll_y());
        assert_eq!(ui.get_current_page(), 1);
    });
}

#[test]
fn tab_goes_from_link_to_link_and_back() {
    on_ui_thread(|| {
        let (ui, _) = common::window(with_annotations(&LINKS, &[]), "Links.pdf", false);
        ui.invoke_focus_viewer();
        settle(ui.window());
        let second = "Link: example.org";
        let tab = |to: Key| {
            key(ui.window(), to);
            settle(ui.window());
            focused(&ui)
        };
        // The words can come after the keyboard. The name is whole then, without another key.
        assert!([WEB, "Link: example.com"].contains(&tab(Key::Tab).as_str()));
        wait_until(WEB, || focused(&ui) == WEB);
        assert_eq!(tab(Key::Tab), second);
        assert_eq!(tab(Key::Backtab), WEB);
        assert_eq!(tab(Key::Tab), second);
        assert!(!tab(Key::Tab).starts_with("Link"));
        // Back from the first one, the keyboard leaves the links as well.
        reach(&ui, second);
        assert_eq!(tab(Key::Backtab), WEB);
        assert!(!tab(Key::Backtab).starts_with("Link"));

        // Another link while the question is there takes the keyboard to it again.
        let read = ui.global::<ReadAloud>();
        reach(&ui, WEB);
        key(ui.window(), Key::Return);
        settle(ui.window());
        ui.invoke_focus_viewer();
        read.invoke_go_link(1);
        settle(ui.window());
        reach(&ui, second);
        key(ui.window(), Key::Return);
        settle(ui.window());
        assert_eq!(ui.get_pending_link_url(), "https://example.org/");
        assert_eq!(focused(&ui), "Open");
    });
}

#[test]
fn a_file_that_forbids_copying_is_still_read_aloud() {
    on_ui_thread(|| {
        let mut edit = EditSession::open(pdf(&[&["For your ears"]]), Limits::attachment()).unwrap();
        let allowed = Allowed {
            copy: false,
            ..Allowed::default()
        };
        // Nothing to open it, something to lift the limits.
        let [opens, lifts] = [0, 8].map(|n| (0..n).filter_map(|i| char::from_digit(i, 10)).collect::<String>());
        edit.protect(Some(Protection::new(&opens, &lifts, allowed).unwrap()))
            .unwrap();
        let (ui, _) = common::window(
            edit.save_bytes(SaveMode::Compact).unwrap(),
            "Locked.pdf",
            false,
        );
        settle(ui.window());
        let all = pages(&ui, "Page 1", "For your ears");
        assert_eq!(names(&all[..2]), ["Page 1", "For your ears"]);
    });
}

#[test]
fn one_column_uses_paragraph_direction_and_keeps_the_reading_page() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let text = [
                "Annual report",
                "المجموع النهائي",
                "Read this paragraph in a narrow window.",
            ];
            let (ui, _) = common::window(pdf(&[&text, &[]]), "Reflow.pdf", rtl);
            ui.set_dark(rtl);
            ui.window().set_size(slint::LogicalSize::new(630., 640.));
            ui.invoke_run_command("reflow".into());
            settle(ui.window());
            let read = ui.global::<ReadAloud>();
            assert!(read.get_reflow());
            let lines = || read.invoke_paragraphs(0, rtl, read.get_version());
            wait_until("reflow paragraphs", || lines().row_count() == 3);
            let p: Vec<_> = lines().iter().collect();
            assert_eq!(p[1].text, text[1]);
            assert_eq!(p[1].language, "ar");
            assert!(p[1].rtl && !p[0].rtl && !p[2].rtl);
            let original = read.get_print_size();
            key(ui.window(), "+");
            assert!(read.get_print_size() > original);
            key(ui.window(), Key::PageDown);
            settle(ui.window());
            assert_eq!(ui.get_current_page(), 2);
            let notice = if rtl {
                "لا يوجد نص قابل للاستخراج"
            } else {
                "No extractable text"
            };
            wait_until("empty page notice", || {
                read.invoke_paragraphs(1, rtl, read.get_version())
                    .iter()
                    .any(|p| p.text.contains(notice))
            });
            key(ui.window(), Key::Escape);
            settle(ui.window());
            assert!(!read.get_reflow());
            assert_eq!(ui.get_current_page(), 2);
            assert!(!ui.get_dirty());
            // The page tools need the page itself: each of the two ends the other.
            let tools = ui.global::<PageTools>();
            ui.invoke_run_command("reflow".into());
            settle(ui.window());
            ui.invoke_run_command("magnifier".into());
            settle(ui.window());
            assert_eq!((read.get_reflow(), tools.get_mode()), (false, 2));
            assert_eq!(ui.get_current_page(), 2);
            ui.invoke_run_command("reflow".into());
            settle(ui.window());
            assert_eq!((read.get_reflow(), tools.get_mode()), (true, 0));
        }
    });
}
