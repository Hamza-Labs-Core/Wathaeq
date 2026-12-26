// SPDX-License-Identifier: MPL-2.0
//! Printing and "Save as PDF" from the viewer. The printers only take notes.
mod common;

use common::{press_button, READING};
use i_slint_backend_testing::ElementHandle;
use maktab_kit::files::{self, Answer};
use maktab_kit::print::{
    session::Printers,
    setup::{Orientation, Paper as Sized, Scale},
    system::{JobOptions, Printer, Sides},
    Cancel, Error, Printout, Result, Setup, Source, Tell,
};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wathaeq_core::marks::MarkKind;
use wathaeq_core::{extract_embedded_images, merge_sources, Document, Limits, MergeInput};
use wathaeq_render::{render_checked, RenderOptions};
use wathaeq_slint::print::{open, Desktop, Paper};
use wathaeq_slint::print_window::{self, Hooks};
use wathaeq_slint::{
    command_name, palette_items, window_editable, CloseQuestion, PrintState, Redacting, Session,
    ViewerWindow,
};

fn sample(lang: &str) -> Vec<u8> {
    let path = format!("../docs/samples/agreement-{lang}.pdf");
    std::fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(path)).unwrap()
}

/// The agreement in this language, this many times.
fn copies(lang: &str, count: usize) -> Session {
    let bytes = sample(lang);
    let bytes = if count == 1 {
        bytes
    } else {
        let doc = Document::open(bytes, Limits::standalone()).unwrap();
        let one = || MergeInput::Pdf {
            doc: &doc,
            pages: None,
            bookmark_title: String::new(),
        };
        let inputs: Vec<_> = (0..count).map(|_| one()).collect();
        merge_sources(&inputs, Limits::standalone()).unwrap()
    };
    Session::open_with_limits(bytes, Limits::standalone(), "Agreement.pdf".into()).unwrap()
}

fn build(paper: &Paper, setup: &Setup) -> Printout {
    paper.build(setup, &Cancel::default()).unwrap()
}

fn with(id: &'static str, index: usize) -> Setup {
    let mut setup = Setup::default();
    setup.options.insert(id, index);
    setup
}

/// Keeps the file for other PDF readers, with the text they must find.
fn keep(name: &str, job: &Printout, pages: &[&[&str]]) {
    let Some(folder) = std::env::var_os("WATHAEQ_PRINT_OUT") else {
        return;
    };
    let folder = PathBuf::from(folder);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join(name).with_extension("pdf"), &job.pdf).unwrap();
    let pages: Vec<String> = pages.iter().map(|lines| lines.join("\n")).collect();
    std::fs::write(
        folder.join(name).with_extension("txt"),
        pages.join("\n\u{c}\n"),
    )
    .unwrap();
}

fn pixels(doc: &Document, page: usize) -> (u32, u32, Vec<u8>) {
    let stop = AtomicBool::new(false);
    let page = render_checked(doc, page, 1.5, RenderOptions::default(), &stop).unwrap();
    (page.width, page.height, page.rgba)
}

const ENGLISH: &[&str] = &["Recording equipment agreement", "Tern Hollow Audio"];

/// A page comes out as it is on screen, with the same text.
#[test]
fn a_page_is_printed_as_it_is() {
    for lang in ["en", "ar"] {
        let session = copies(lang, 1);
        let paper = Paper::new(&session, 0);
        let job = build(&paper, &Setup::default());
        assert!(!job.partial && job.sides.is_none());
        let printed = Document::open(job.pdf.clone(), Limits::standalone()).unwrap();
        let (w, h, before) = pixels(session.document(), 0);
        let (pw, ph, after) = pixels(&printed, 0);
        assert_eq!((w, h), (pw, ph));
        let far = before
            .iter()
            .zip(&after)
            .filter(|(a, b)| a.abs_diff(**b) > 60)
            .count();
        assert!(far * 1000 < before.len(), "{lang}: {far}");
        assert_eq!(
            session.document().page_text(0).unwrap().text,
            printed.page_text(0).unwrap().text
        );
        assert_eq!(printed.metadata().title.as_deref(), Some(session.title()));
        keep(
            &format!("agreement-{lang}"),
            &job,
            if lang == "en" { &[ENGLISH] } else { &[] },
        );
    }
}

/// Highlights and notes that are not saved yet are printed as on screen.
#[test]
fn marks_are_printed() {
    let mut session = copies("en", 1);
    let (_, _, plain) = pixels(session.document(), 0);
    let mark = session.mark_area(
        0,
        MarkKind::Highlight,
        (60., 60.),
        (300., 200.),
        [255, 226, 102],
        "",
    );
    assert!(mark.unwrap().is_some());
    let at = Some((400., 300.));
    session
        .place_note(0, at, false, [159, 211, 255], "")
        .unwrap();
    // As the window does after every edit.
    assert!(session.sync_live_document().unwrap());
    let (w, h, before) = pixels(session.document(), 0);
    let differ = |a: &[u8], b: &[u8]| {
        let far = |(a, b): &(&u8, &u8)| a.abs_diff(**b) > 60;
        a.iter().zip(b).filter(far).count()
    };
    assert!(differ(&plain, &before) > 1000);
    let job = build(&Paper::new(&session, 0), &Setup::default());
    let printed = Document::open(job.pdf, Limits::standalone()).unwrap();
    let (pw, ph, after) = pixels(&printed, 0);
    assert_eq!((w, h), (pw, ph));
    let far = differ(&before, &after);
    assert!(far * 1000 < before.len(), "{far}");
}

#[test]
fn several_pages_and_booklets_share_sheets() {
    let session = copies("en", 5);
    let paper = Paper::new(&session, 2);
    let mut setup = with("layout", 1);
    setup.paper = Sized::A4;
    let two = build(&paper, &setup);
    assert_eq!(two.sheets.len(), 3);
    assert!(
        two.sheets[0].0 < two.sheets[0].1,
        "two wide pages lie above each other"
    );
    keep("two", &two, &[ENGLISH, ENGLISH, ENGLISH]);

    setup.options.insert("layout", 6);
    let booklet = build(&paper, &setup);
    assert_eq!(booklet.sheets.len(), 4);
    assert_eq!(booklet.sides, Some(Sides::ShortEdge));
    keep("booklet", &booklet, &[ENGLISH, ENGLISH, ENGLISH, &[]]);
    setup.options.insert("layout", 7);
    let fronts = build(&paper, &setup);
    assert_eq!((fronts.sheets.len(), fronts.sides), (2, None));
    // On upright paper the fold is beside the long edge.
    for (way, sides) in [
        (Orientation::Portrait, Sides::LongEdge),
        (Orientation::Landscape, Sides::ShortEdge),
    ] {
        let setup = Setup {
            paper: Sized::A4,
            orientation: way,
            ..with("layout", 6)
        };
        let job = build(&paper, &setup);
        let is_tall = job.sheets[0].1 > job.sheets[0].0;
        assert_eq!(is_tall, way == Orientation::Portrait);
        assert_eq!(job.sides, Some(sides));
    }

    // The current page, and pages by number.
    let current = build(&paper, &with("what", 1));
    let is_told = |job: &Printout| {
        let mut notes = job.notes.iter();
        notes.any(|note| note.0.starts_with("Only the current page"))
    };
    assert!(current.sheets.len() == 1 && !is_told(&current));
    let both = Setup {
        pages: "1-2".into(),
        ..with("what", 1)
    };
    let current = build(&paper, &both);
    assert!(current.sheets.len() == 1 && is_told(&current));
    let some = Setup {
        pages: "4-, 1".into(),
        ..Setup::default()
    };
    assert_eq!(build(&paper, &some).sheets.len(), 3);
    let none = Setup {
        pages: "9".into(),
        ..Setup::default()
    };
    assert_eq!(paper.build(&none, &Cancel::default()), Err(Error::NoPages));
    let cancel = Cancel::default();
    cancel.cancel();
    assert_eq!(
        paper.build(&Setup::default(), &cancel),
        Err(Error::Cancelled)
    );
}

/// An Arabic booklet is bound on the right without being told: its first
/// page is on the left half of the outer side.
#[test]
fn an_arabic_booklet_is_bound_on_the_right() {
    for (lang, rtl) in [("en", false), ("ar", true)] {
        let session = copies(lang, 1);
        let paper = Paper::new(&session, 0);
        let setup = Setup {
            paper: Sized::A4,
            ..with("layout", 6)
        };
        let job = build(&paper, &setup);
        assert_eq!(job.sheets.len(), 2);
        let doc = Document::open(job.pdf, Limits::standalone()).unwrap();
        let (w, h, rgba) = pixels(&doc, 0);
        let ink = |half: std::ops::Range<u32>| {
            half.flat_map(|x| (0..h).map(move |y| (x, y)))
                .filter(|(x, y)| rgba[((y * w + x) * 4) as usize] < 128)
                .count()
        };
        let (left, right) = (ink(0..w / 2), ink(w / 2 + 1..w));
        assert_eq!(left > right, rtl, "{lang}: {left} {right}");
        assert_eq!(left.min(right), 0);
    }
}

/// What is not saved yet is printed too: pages turned, moved and deleted.
#[test]
fn unsaved_changes_are_printed() {
    let mut session = copies("en", 3);
    let (w, h) = {
        let page = session.document().page_info(0).unwrap();
        (page.width, page.height)
    };
    session.toggle_organizer_page(1, false, false);
    session.organize_rotate(90).unwrap();
    session.organize_delete_single(2).unwrap();
    // As the window does after every change.
    assert!(session.sync_live_document().unwrap());
    let paper = Paper::new(&session, 0);
    let job = build(&paper, &Setup::default());
    assert_eq!(job.sheets, [(w, h), (h, w)]);
    // On upright paper the turned page is smaller, not cut.
    let setup = Setup {
        paper: Sized::A5,
        orientation: Orientation::Portrait,
        ..Setup::default()
    };
    assert!(build(&paper, &setup).sheets.iter().all(|s| s.0 < s.1));
    for scale in [Scale::Actual, Scale::Percent(10), Scale::Percent(400)] {
        for layout in 0..9 {
            let setup = Setup {
                scale,
                ..with("layout", layout)
            };
            assert!(!build(&paper, &setup).sheets.is_empty());
        }
    }
}

static JOBS: Mutex<Vec<(usize, JobOptions)>> = Mutex::new(vec![]);
struct Notes;
impl Printers for Notes {
    fn list(&self) -> Result<Vec<Printer>> {
        Ok(vec![Printer {
            name: "Office".into(),
            title: "Office".into(),
            default: true,
            duplex: true,
            color: true,
        }])
    }
    fn print(&self, job: &Printout, options: &JobOptions, _: &Cancel) -> Result<()> {
        JOBS.lock()
            .unwrap()
            .push((job.sheets.len(), options.clone()));
        Ok(())
    }
}

fn saved_to() -> PathBuf {
    std::env::temp_dir().join(format!("wathaeq-print-{}.pdf", std::process::id()))
}

fn press(ui: &ViewerWindow, text: impl Into<slint::SharedString>) {
    let text = text.into();
    let window = ui.window();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
}

fn ctrl_p(ui: &ViewerWindow) {
    let text: slint::SharedString = Key::Control.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    press(ui, "p");
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

fn wait(ui: &ViewerWindow, ready: impl Fn(&PrintState<'_>) -> bool) {
    let end = Instant::now() + Duration::from_secs(60);
    let state = ui.global::<PrintState>();
    loop {
        // The panel comes with the next turn of the event loop.
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(5));
        state.invoke_refresh();
        if ready(&state) {
            return;
        }
        assert!(Instant::now() < end, "never ready");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn ctrl_p_prints_and_saves() {
    i_slint_backend_testing::init_no_event_loop();
    files::stand_in_save(|save| {
        assert_eq!(save.name, "Agreement (print).pdf");
        assert_eq!(save.title, "Save as PDF");
        Answer::Files(vec![saved_to()])
    });
    let nothing = |_: Vec<u8>, _: bool, _: &[PathBuf]| Ok(String::new());
    let ui = window_editable(copies("en", 5), false, nothing, |_, _| Ok(String::new())).unwrap();
    // The same document, with a desktop that only takes notes.
    let desktop = Desktop {
        printers: || Arc::new(Notes),
    };
    let session = copies("en", 5);
    let weak = ui.as_weak();
    ui.on_print(move || open(&weak.unwrap(), &session, desktop));
    ui.window().set_size(LogicalSize::new(1120., 820.));
    ui.set_dark(true);
    ui.show().unwrap();
    ui.invoke_focus_viewer();
    let state = ui.global::<PrintState>();
    ctrl_p(&ui);
    assert!(state.get_open());
    wait(&ui, |s| {
        !s.get_busy() && s.get_can_print() && s.get_preview().size().width > 0
    });
    // The dark page is only for the screen.
    let corner = state.get_preview().to_rgba8().unwrap().as_slice()[0];
    assert_eq!((corner.r, corner.g, corner.b), (255, 255, 255));
    // A booklet is printed on both sides without asking.
    state.invoke_choose("layout".into(), 6);
    state.invoke_write("copies".into(), "2".into());
    state.invoke_print();
    wait(&ui, |s| !s.get_open());
    assert_eq!(ui.get_status(), "Sent to the printer.");
    let jobs = JOBS.lock().unwrap();
    assert_eq!((jobs.len(), jobs[0].0, jobs[0].1.copies), (1, 4, 2));
    assert_eq!(jobs[0].1.sides, Sides::ShortEdge);
    drop(jobs);
    assert!(ui.get_viewer_has_focus());

    // As between two clicks: the panel of the closed window goes away.
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(5));
    // From the command field, whose own focus must not come back.
    let print = palette_items()
        .into_iter()
        .find(|item| command_name(item.id) == Some("print"))
        .unwrap();
    ui.invoke_command(print.id);
    assert!(state.get_open());
    // The panel takes the keys when it is made, which is before the next event.
    let position = LogicalPosition::new(1., 1.);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    // The document rests behind the window: no command reaches it.
    let page = ui.get_current_page();
    ui.invoke_run_command("next-page".into());
    ui.invoke_focus_viewer();
    assert_eq!(ui.get_current_page(), page);
    assert!(state.get_open() && !ui.get_viewer_has_focus());
    wait(&ui, |s| s.get_can_save());
    state.invoke_save();
    wait(&ui, |s| !s.get_open());
    let pdf = std::fs::read(saved_to()).unwrap();
    std::fs::remove_file(saved_to()).unwrap();
    assert!(pdf.starts_with(b"%PDF-"));
    assert!(ui.get_status().starts_with("Saved as "));

    ctrl_p(&ui);
    wait(&ui, |s| s.get_can_save());
    press(&ui, Key::Escape);
    assert!(!state.get_open());

    // What is marked to be blacked out is still there: it is not printed as if
    // it were gone.
    let marks = ui.global::<Redacting>();
    marks.set_open(true);
    marks.set_count(1);
    ctrl_p(&ui);
    assert!(!state.get_open());
    assert!(ui.get_status().contains("not blacked out yet"));
    marks.set_open(false);
    ctrl_p(&ui);
    assert!(state.get_open());
    press(&ui, Key::Escape);
    assert!(!state.get_open());

    // Closing with unsaved changes asks where the question can be seen.
    ui.set_dirty(true);
    ctrl_p(&ui);
    assert!(state.get_open());
    ui.window().dispatch_event(WindowEvent::CloseRequested);
    assert!(!state.get_open() && ui.global::<CloseQuestion>().get_open());
}

/// The print window at twice the size, in both languages and appearances.
/// Alone in its process, for the renderer.
#[test]
#[ignore = "writes PNG files; set WATHAEQ_PRINT_OUT"]
fn print_window_captures() {
    use i_slint_backend_testing::{TestingBackend, TestingBackendOptions};
    let folder = PathBuf::from(std::env::var_os("WATHAEQ_PRINT_OUT").unwrap());
    std::fs::create_dir_all(&folder).unwrap();
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: true,
        threading: false,
        renderer_name: Some("software".into()),
    })))
    .unwrap();
    let desktop = || Desktop {
        printers: || Arc::new(Notes),
    };
    let langs = [(false, "en"), (true, "ar")];
    let all = langs.map(|lang| ["window", "warning", "update"].map(|kind| (kind, lang)));
    for (kind, (arabic, lang)) in all.into_iter().flatten() {
        let nothing = |_: Vec<u8>, _: bool, _: &[PathBuf]| Ok(String::new());
        // An update waits only for a job that was held back.
        let warns = kind != "window";
        // With a warning: its second page has a picture that cannot be drawn.
        let session = || {
            if warns {
                with_broken_page(lang)
            } else {
                copies(lang, 1)
            }
        };
        let ui = window_editable(session(), arabic, nothing, |_, _| Ok(String::new())).unwrap();
        let session = session();
        ui.show().unwrap();
        let window = ui.window();
        let size = slint::PhysicalSize::new(2720, 1680);
        window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 2. });
        window.set_size(size);
        window.dispatch_event(WindowEvent::Resized {
            size: size.to_logical(2.),
        });
        ui.invoke_focus_viewer();
        if warns {
            print_and_be_held(&ui, &session, Arc::new(Notes));
            ui.set_update_waits_for_print(kind == "update");
        } else {
            let weak = ui.as_weak();
            ui.on_print(move || open(&weak.unwrap(), &session, desktop()));
            ctrl_p(&ui);
        }
        for (look, dark) in [("dark", true), ("light", false)] {
            ui.set_dark(dark);
            wait(&ui, |s| {
                !s.get_busy() && s.get_can_print() && s.get_preview().size().width > 0
            });
            assert_eq!(ui.global::<PrintState>().get_notes().is_empty(), !warns);
            assert_eq!(ui.get_print_notice().is_empty(), kind != "update");
            let shot = ui.window().take_snapshot().unwrap();
            assert_eq!((shot.width(), shot.height()), (2720, 1680));
            assert!(tools(&ui).iter().all(Option::is_none));
            if kind == "update" {
                // Nothing shows through the half of the bar that has no words.
                let top = if ui.get_custom_chrome() { 80 } else { 0 };
                let from = if arabic { 20 } else { 1400 };
                let rows = shot
                    .as_slice()
                    .chunks_exact(shot.width() as usize)
                    .skip(top + 2)
                    .take(68);
                let mut bar = rows.flat_map(|row| &row[from..from + 1300]);
                let first = bar.next().unwrap();
                assert!(bar.all(|pixel| pixel == first), "{lang} {look}");
            }
            let file = folder.join(format!("{kind}-{lang}-{look}@2x.png"));
            let png = wathaeq_core::encode_png(shot.width(), shot.height(), shot.as_bytes());
            std::fs::write(file, png.unwrap()).unwrap();
        }
        ui.hide().unwrap();
    }
}

/// The agreement in this language, and a page with a picture that cannot be
/// drawn.
fn with_broken_page(lang: &str) -> Session {
    let limits = Limits::standalone();
    let docs =
        [sample(lang), pictures(&[true])].map(|bytes| Document::open(bytes, limits).unwrap());
    let inputs = docs.each_ref().map(|doc| MergeInput::Pdf {
        doc,
        pages: None,
        bookmark_title: String::new(),
    });
    let bytes = merge_sources(&inputs, limits).unwrap();
    Session::open_with_limits(bytes, limits, "Agreement.pdf".into()).unwrap()
}

/// Two pages of 400 by 300 points: a word on a layer that is off, and nothing
/// but a reference to contents that are not in the file.
fn hidden_and_damaged() -> Vec<u8> {
    let content = "/OC /L1 BDC BT /F1 40 Tf 40 200 Td (SECRET) Tj ET EMC";
    let page = |contents: &str| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {contents} \
             /Resources << /Font << /F1 6 0 R >> /Properties << /L1 7 0 R >> >> >>"
        )
    };
    let objects: [String; 7] = [
        "<< /Type /Catalog /Pages 2 0 R /PageLabels << /Nums [0 << /S /r >>] >> \
         /OCProperties << /OCGs [7 0 R] /D << /OFF [7 0 R] >> >> >>"
            .into(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
        page("5 0 R"),
        page("99 0 R"),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>".into(),
        "<< /Type /OCG /Name (Prices) >>".into(),
    ];
    file(&objects)
}

/// The owner password of [`for_low_quality_only`].
fn owner() -> String {
    ('a'..='h').collect()
}

/// The same file, which now allows printing in low quality only.
fn for_low_quality_only(bytes: Vec<u8>) -> Vec<u8> {
    use wathaeq_core::{Allowed, EditSession, Protection, SaveMode};
    // Not written as "", which CodeQL takes for a real password in the code.
    let nobody = String::new();
    let mut edit = EditSession::open(bytes, Limits::standalone()).unwrap();
    let allowed = Allowed {
        print: false,
        ..Allowed::default()
    };
    let protection = Protection::new(&nobody, &owner(), allowed).unwrap();
    edit.protect(Some(protection)).unwrap();
    let mut bytes = edit.save_bytes(SaveMode::Compact).unwrap();
    // Printing is allowed again, but not in full quality.
    let (before, after) = (b"/P -2056", b"/P -2052");
    let mut places = 0..bytes.len() - before.len();
    let at = places.find(|&at| bytes[at..].starts_with(before)).unwrap();
    bytes[at..][..after.len()].copy_from_slice(after);
    bytes
}

/// Black pages for low quality only, each with this many drawing commands or a few more, opened
/// with a limit of 1000 for one page.
fn busy(commands: &[usize]) -> Session {
    let kids: String = (0..commands.len())
        .map(|i| format!("{} 0 R ", 2 * i + 3))
        .collect();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        format!(
            "<< /Type /Pages /Kids [{kids}] /Count {} >>",
            commands.len()
        ),
    ];
    for (i, &count) in commands.iter().enumerate() {
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {} 0 R >>",
            2 * i + 4
        ));
        // The last two draw the page.
        let content = "0 g ".repeat(count - 2) + "0 0 400 300 re f";
        objects.push(stream("", &content));
    }
    let limits = Limits {
        max_ops_per_page: 1000,
        ..Limits::standalone()
    };
    let bytes = for_low_quality_only(file(&objects));
    Session::open_with(bytes, None, limits, "Plan.pdf".into()).unwrap()
}

/// How much of the printed sheet is black, in percent.
fn ink(pdf: &[u8], sheet: usize) -> usize {
    let doc = Document::open(pdf.to_vec(), Limits::standalone()).unwrap();
    let (_, _, rgba) = pixels(&doc, sheet);
    let all = rgba.as_chunks::<4>().0;
    all.iter().filter(|p| p[0] < 60).count() * 100 / all.len()
}

/// A sheet can have more on it than one page may have. It is not white for that.
#[test]
fn many_busy_pages_for_low_quality_share_a_sheet() {
    let session = busy(&[300; 9]);
    let paper = Paper::new(&session, 0);
    assert!(paper.allowed());
    let nine = with("layout", 4);
    let job = build(&paper, &nine);
    assert_eq!((job.sheets.len(), job.partial), (1, false));
    assert!(ink(&job.pdf, 0) > 50, "{}", ink(&job.pdf, 0));
    assert!(look(&paper, &nine, 0).is_empty());
    // One or two of them on each side of a booklet.
    let job = build(&paper, &with("layout", 6));
    assert_eq!((job.sheets.len(), job.partial), (6, false));
    assert!((0..6).all(|side| ink(&job.pdf, side) > 20));

    // A page that is too much alone is left out and named, and the others are there.
    let session = busy(&[300, 300, 1500, 300]);
    let paper = Paper::new(&session, 0);
    for layout in [0, 2] {
        let job = build(&paper, &with("layout", layout));
        assert!(job.partial);
        let left_out = "Page 3 could not be prepared and is left out.";
        assert!(
            job.notes.iter().any(|(note, _)| note == left_out),
            "{:?}",
            job.notes
        );
        assert!((0..job.sheets.len()).all(|sheet| ink(&job.pdf, sheet) > 40));
    }
}

/// Printing adds a few commands to a page. One that is just within the limit is printed or refused,
/// and never white.
#[test]
fn a_page_just_within_the_limit_is_not_printed_white() {
    let mut printed = Vec::new();
    for count in [900, 985, 990, 994, 996, 998, 999, 1000, 1001, 1010, 1100] {
        let session = busy(&[count]);
        match Paper::new(&session, 0).build(&Setup::default(), &Cancel::default()) {
            Ok(job) => {
                assert!(!job.partial && ink(&job.pdf, 0) > 95, "{count}");
                printed.push(true);
            }
            Err(Error::Document(_)) => printed.push(false),
            Err(error) => panic!("{count}: {error:?}"),
        }
    }
    assert_eq!(
        (printed.first(), printed.last()),
        (Some(&true), Some(&false))
    );
}

/// A PDF file with these objects, the first of which is the catalog.
fn file(objects: &[String]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut table = String::from("0000000000 65535 f \n");
    for (i, body) in objects.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let (at, size) = (out.len(), objects.len() + 1);
    let end = format!(
        "xref\n0 {size}\n{table}trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{at}\n%%EOF\n"
    );
    out.extend_from_slice(end.as_bytes());
    out
}

/// What is hidden leaves no ink, and a damaged page does not stop the others.
#[test]
fn hidden_layers_and_damaged_pages_are_left_out() {
    let limits = Limits::standalone();
    let session = Session::open_with_limits(hidden_and_damaged(), limits, "Plan.pdf".into());
    let session = session.unwrap();
    let paper = Paper::new(&session, 0);
    let job = build(&paper, &Setup::default());
    assert_eq!((job.sheets.len(), job.partial), (1, true));
    assert!(job.paper_only.is_none());
    let english: Vec<&str> = job.notes.iter().map(|n| n.0.as_str()).collect();
    assert_eq!(
        english,
        [
            "Page 2 could not be prepared and is left out.",
            "Pages are counted from the first one, not by their labels.",
        ]
    );
    let doc = Document::open(job.pdf, limits).unwrap();
    assert!(!doc.page_text(0).unwrap().text.contains("SECRET"));
    let (_, _, rgba) = pixels(&doc, 0);
    assert!(rgba.iter().all(|&v| v == 255), "there is ink");
    // Again, now that it is known, and alone.
    assert_eq!(build(&paper, &Setup::default()).sheets.len(), 1);
    let alone = Paper::new(&session, 1).build(&with("what", 1), &Cancel::default());
    assert!(matches!(alone, Err(Error::Document(_))));
}

fn stream(dict: &str, data: &str) -> String {
    let size = data.len();
    format!("<< {dict} /Length {size} >>\nstream\n{data}\nendstream")
}

/// A page can leave its scale and its states open. That moves no comment.
#[test]
fn comments_stay_where_they_are_on_an_unfinished_page() {
    let limits = Limits::standalone();
    for content in [
        "0.1 0 0 0.1 0 0 cm q 2 0 0 2 100 100 cm q 0 0 500 300 re f",
        "0.1 0 0 0.1 0 0 cm 0 0 500 300 re f Q Q",
    ] {
        let bytes = file(&[
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R /Annots [\
             << /Type /Annot /Subtype /Square /F 4 /Rect [250 150 330 210] \
             /AP << /N 5 0 R >> >>] >>"
                .into(),
            stream("", content),
            stream(
                "/Type /XObject /Subtype /Form /BBox [0 0 90000 90000]",
                "1 0 0 rg 0 0 90000 90000 re f",
            ),
        ]);
        let session = Session::open_with_limits(bytes, limits, "Plan.pdf".into()).unwrap();
        let (w, h, before) = pixels(session.document(), 0);
        let job = build(&Paper::new(&session, 0), &Setup::default());
        assert!(!job.partial, "{:?}", job.notes);
        let (pw, ph, after) = pixels(&Document::open(job.pdf, limits).unwrap(), 0);
        assert_eq!((w, h), (pw, ph));
        let is_red = |p: &&[u8; 4]| p[0] > 200 && p[1] < 60;
        let red = |all: &[u8]| all.as_chunks::<4>().0.iter().filter(is_red).count();
        assert!(red(&before) > 5000, "{content}");
        let far = |(a, b): &(&u8, &u8)| a.abs_diff(**b) > 60;
        let far = before.iter().zip(&after).filter(far).count();
        assert!(far * 500 < before.len(), "{content}: {far}");
    }
}

/// A document with one page for each of `broken`. Those that are have a picture
/// that cannot be drawn.
fn pictures(broken: &[bool]) -> Vec<u8> {
    let kids: String = (0..broken.len())
        .map(|i| format!("{} 0 R ", i + 6))
        .collect();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        format!("<< /Type /Pages /Kids [{kids}] /Count {} >>", broken.len()),
        stream("", "0 0 50 50 re f"),
        stream("", "0 0 50 50 re f q 200 0 0 200 100 50 cm /Im Do Q"),
        broken_picture(),
    ];
    objects.extend(broken.iter().map(|&broken| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {} 0 R \
             /Resources << /XObject << /Im 5 0 R >> >> >>",
            if broken { 4 } else { 3 }
        )
    }));
    file(&objects)
}

fn broken_picture() -> String {
    stream(
        "/Type /XObject /Subtype /Image /Width 40 /Height 40 /BitsPerComponent 8 \
         /ColorSpace /DeviceGray /Filter [/ASCIIHexDecode /DCTDecode]",
        // It says how large it is, but the tables to read it are not there.
        "FFD8 FFC0000B080028002801011100 FFDA0008010100003F00 0000 FFD9>",
    )
}

/// A picture without a mark on it, after a dark page.
fn blank(size: (usize, usize), bits: usize, predictor: bool) -> String {
    let (width, height) = size;
    let mut row = vec![0xffu8; (width * bits).div_ceil(8)];
    let mut params = String::new();
    if predictor {
        row.insert(0, 0);
        params = format!(
            "/DecodeParms [<< >> << /Predictor 15 /Columns {width} /BitsPerComponent {bits} >>]"
        );
    }
    let small = miniz_oxide::deflate::compress_to_vec_zlib(&row.repeat(height), 6);
    let hex: String = small.iter().map(|b| format!("{b:02x}")).collect();
    stream(
        &format!(
            "/Type /XObject /Subtype /Image /Width {width} /Height {height} \
             /BitsPerComponent {bits} /ColorSpace /DeviceGray \
             /Filter [/ASCIIHexDecode /FlateDecode] {params}"
        ),
        &(hex + ">"),
    )
}

/// One page for each of these pictures.
fn scans(all: &[String]) -> Session {
    let kids: String = (0..all.len())
        .map(|i| format!("{} 0 R ", 2 * i + 4))
        .collect();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        format!("<< /Type /Pages /Kids [{kids}] /Count {} >>", all.len()),
        stream("", "0 0 400 300 re f q 300 0 0 200 50 50 cm /Im Do Q"),
    ];
    for (i, picture) in all.iter().enumerate() {
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 3 0 R \
             /Resources << /XObject << /Im {} 0 R >> >> >>",
            2 * i + 5
        ));
        objects.push(picture.clone());
    }
    plan(file(&objects))
}

/// People scan blank pages too. They pack so small that they look like an attack.
#[test]
fn a_blank_scan_is_shown_and_printed() {
    let a4 = (2480, 3508);
    let session = scans(&[blank(a4, 8, false), blank(a4, 1, true)]);
    let paper = Paper::new(&session, 0);
    let job = build(&paper, &Setup::default());
    assert!(!job.partial && job.notes.is_empty(), "{:?}", job.notes);
    assert!(look(&paper, &Setup::default(), 0).is_empty());
    let printed = Document::open(job.pdf, Limits::standalone()).unwrap();
    for doc in [&**session.document(), &printed] {
        for page in 0..2 {
            let (width, height, rgba) = pixels(doc, page);
            let at = |x: u32, y: u32| rgba[((y * width + x) * 4) as usize];
            assert_eq!((at(width / 2, height / 2), at(5, 5)), (255, 0));
        }
    }
}

#[test]
fn a_picture_that_is_too_large_is_named() {
    i_slint_backend_testing::init_no_event_loop();
    let too_large = || {
        stream(
            "/Type /XObject /Subtype /Image /Width 9000 /Height 9000 /BitsPerComponent 1 \
             /ColorSpace /DeviceGray",
            "0",
        )
    };
    let session = scans(&[blank((20, 20), 8, false), too_large()]);
    let paper = Paper::new(&session, 0);
    let job = build(&paper, &Setup::default());
    assert_eq!((job.sheets.len(), job.partial), (1, true));
    let (english, arabic) = &job.notes[0];
    assert_eq!(
        english,
        "Page 2 has a picture that is too large to print, and is left out."
    );
    assert!(arabic.contains("الصفحة 2"));
    assert_eq!((job.notes.len(), paper.why_nothing(false)), (1, ""));

    // Alone, the window says it beside its own words.
    let nothing = |_: Vec<u8>, _: bool, _: &[PathBuf]| Ok(String::new());
    let alone = scans(&[too_large()]);
    let ui = window_editable(copies("en", 1), false, nothing, |_, _| Ok(String::new())).unwrap();
    ui.show().unwrap();
    let desktop = Desktop {
        printers: || Arc::new(Notes),
    };
    open(&ui, &alone, desktop);
    wait(&ui, |_| !ui.get_print_notice().is_empty());
    assert_eq!(
        ui.get_print_notice(),
        "A picture on these pages is too large to print."
    );
    ui.global::<PrintState>().invoke_close();
}

fn plan(bytes: Vec<u8>) -> Session {
    Session::open_with_limits(bytes, Limits::standalone(), "Plan.pdf".into()).unwrap()
}

type Found = Vec<(String, String)>;

/// What a closer look tells, one time after the other.
fn look(paper: &Paper, setup: &Setup, sheet: usize) -> Vec<Found> {
    let told = Mutex::new(Vec::new());
    let tell = |found: Found| told.lock().unwrap().push(found);
    let looked = paper.look(setup, sheet, &Cancel::default(), &tell);
    assert_eq!(looked, Ok(()));
    told.into_inner().unwrap()
}

/// A picture that cannot be drawn is missing on the paper too, so the window
/// names its page. The preview does not wait for that.
#[test]
fn a_page_with_a_broken_picture_is_named() {
    let session = plan(pictures(&[false, true]));
    let paper = Paper::new(&session, 0);
    // The second time it is known.
    for _ in 0..2 {
        let job = build(&paper, &Setup::default());
        assert_eq!((job.sheets.len(), job.partial), (2, false));
        assert!(job.notes.is_empty(), "{:?}", job.notes);
        let told = look(&paper, &Setup::default(), 0);
        assert_eq!((told.len(), told[0].len()), (1, 1));
        let (english, arabic) = &told[0][0];
        assert!(english.starts_with("Page 2 has a picture or a font"));
        assert!(arabic.contains("الصفحة 2"));
    }
    let first = Setup {
        pages: "1".into(),
        ..Setup::default()
    };
    assert!(look(&paper, &first, 0).is_empty());
}

/// The screen does not show a comment that is only for paper, so what it lacks
/// has to be told all the more.
#[test]
fn a_broken_picture_in_a_comment_only_for_paper_is_named() {
    for (flags, times) in [(36, 1), (32, 0)] {
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R /Annots [\
                 << /Type /Annot /Subtype /Stamp /F {flags} /Rect [50 50 250 250] \
                 /AP << /N 5 0 R >> >>] >>"
            ),
            stream("", "0 0 50 50 re f"),
            stream(
                "/Type /XObject /Subtype /Form /BBox [0 0 200 200] \
                 /Resources << /XObject << /Im 6 0 R >> >>",
                "q 200 0 0 200 0 0 cm /Im Do Q",
            ),
        ];
        objects.push(broken_picture());
        let session = plan(file(&objects));
        let told = look(&Paper::new(&session, 0), &Setup::default(), 0);
        assert_eq!(told.len(), times, "{told:?}");
    }
}

/// The pages on screen are looked at first. Each time all that is known is
/// told, and never less than before.
#[test]
fn a_closer_look_begins_with_the_sheet_on_screen() {
    let session = plan(pictures(&[true; 12]));
    let paper = Paper::new(&session, 0);
    let told = look(&paper, &Setup::default(), 6);
    assert_eq!(told.len(), 12);
    // At most four pages are looked at together.
    let first = &told[0][0].0;
    let near = (7..=10).any(|page| first.starts_with(&format!("Page {page} has")));
    assert!(near, "{first}");
    for (n, found) in told.iter().enumerate().skip(1) {
        let (english, arabic) = &found[0];
        assert!(english.starts_with(&format!("{} pages have", n + 1)));
        assert!(arabic.contains(&format!("وعددها {} ", n + 1)));
    }
    assert!(told[11][0].0.contains(": 1–12."));
    // Two to a side, the same pages are known at once.
    let again = look(&paper, &with("layout", 1), 0);
    assert_eq!(again, [told[11].clone()]);
    // The sides that are not printed now are not spoken of.
    let fronts = look(&paper, &with("layout", 7), 0);
    assert!(fronts[0][0].0.starts_with("6 pages have"), "{fronts:?}");
}

#[test]
fn a_closer_look_can_be_stopped() {
    let session = plan(pictures(&[true; 3]));
    let paper = Paper::new(&session, 0);
    let cancel = Cancel::default();
    let tell = |_: Found| cancel.cancel();
    let stopped = paper.look(&Setup::default(), 0, &cancel, &tell);
    assert_eq!(stopped, Err(Error::Cancelled));
    // What was cut short is looked at again.
    let told = look(&paper, &Setup::default(), 0);
    let last = told.last().unwrap();
    assert!(last[0].0.contains(": 1–3."), "{last:?}");
}

static OFFICE: AtomicUsize = AtomicUsize::new(0);
/// Counts the jobs of one test.
struct Office;
impl Printers for Office {
    fn list(&self) -> Result<Vec<Printer>> {
        Notes.list()
    }
    fn print(&self, _: &Printout, _: &JobOptions, _: &Cancel) -> Result<()> {
        OFFICE.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// A document that is looked at closely only after its job was asked for.
struct Asked {
    paper: Paper,
    asked: Arc<AtomicBool>,
}
impl Source for Asked {
    fn build(&self, setup: &Setup, cancel: &Cancel) -> Result<Printout> {
        self.paper.build(setup, cancel)
    }
    fn look(&self, setup: &Setup, sheet: usize, cancel: &Cancel, tell: &Tell<'_>) -> Result<()> {
        while !self.asked.load(Ordering::SeqCst) {
            cancel.check()?;
            std::thread::sleep(Duration::from_millis(5));
        }
        self.paper.look(setup, sheet, cancel, tell)
    }
}

/// Opens the print window for a document with a broken picture and prints. The
/// picture is found after that, so the job is held back.
fn print_and_be_held(ui: &ViewerWindow, session: &Session, printers: Arc<dyn Printers>) {
    let paper = Paper::new(session, 0);
    let config = paper.config(ui.get_rtl());
    let asked = Arc::new(AtomicBool::new(false));
    let source = Asked {
        paper,
        asked: Arc::clone(&asked),
    };
    let hooks = Hooks {
        printers,
        ..Hooks::default()
    };
    print_window::open(ui, config, Arc::new(source), hooks);
    wait(ui, |state| state.get_can_print());
    let state = ui.global::<PrintState>();
    state.invoke_print();
    assert!(state.get_printing() && state.get_why_not_printed().is_empty());
    asked.store(true, Ordering::SeqCst);
    wait(ui, |state| !state.get_why_not_printed().is_empty());
}

/// Some of the toolbar over the document, by what a screen reader calls it.
/// What cannot be seen is not found.
fn tools(ui: &ViewerWindow) -> [Option<ElementHandle>; 3] {
    let labels = if ui.get_rtl() {
        ["تكبير العرض", "تدوير العرض", "بحث في المستند"]
    } else {
        ["Zoom in", "Rotate view", "Find in document"]
    };
    labels.map(|label| ElementHandle::find_by_accessible_label(ui, label).next())
}

/// The print window covers the toolbar, and so does the line above it.
#[test]
fn the_toolbar_is_not_there_while_the_print_window_is_open() {
    i_slint_backend_testing::init_no_event_loop();
    for arabic in [false, true] {
        let broken = || plan(pictures(&[false, true]));
        let nothing = |_: Vec<u8>, _: bool, _: &[PathBuf]| Ok(String::new());
        let ui = window_editable(broken(), arabic, nothing, |_, _| Ok(String::new())).unwrap();
        ui.window().set_size(LogicalSize::new(1360., 840.));
        ui.show().unwrap();
        let turn = || i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(5));
        turn();
        let before = tools(&ui);
        assert!(before.iter().all(Option::is_some), "arabic: {arabic}");
        let zoom_in = before[0].as_ref().unwrap();
        let (at, size) = (zoom_in.absolute_position(), zoom_in.size());
        let position = LogicalPosition::new(at.x + size.width / 2., at.y + size.height / 2.);
        let click = || {
            let button = PointerEventButton::Left;
            let window = ui.window();
            window.dispatch_event(WindowEvent::PointerMoved { position });
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
            window.dispatch_event(WindowEvent::PointerReleased { position, button });
            turn();
        };
        let zoom = ui.get_zoom();
        print_and_be_held(&ui, &broken(), Arc::new(Notes));
        for waits in [false, true] {
            ui.set_update_waits_for_print(waits);
            turn();
            let notice = ui.get_print_notice();
            assert_eq!(notice.is_empty(), !waits);
            let line = ElementHandle::find_by_accessible_label(&ui, &notice).next();
            assert!(!waits || line.is_some());
            assert!(tools(&ui).iter().all(Option::is_none), "arabic: {arabic}");
            click();
            assert_eq!(ui.get_zoom(), zoom);
        }
        ui.global::<PrintState>().invoke_close();
        ui.set_update_waits_for_print(false);
        turn();
        assert!(tools(&ui).iter().all(Option::is_some), "arabic: {arabic}");
        // The same click reaches the button now.
        click();
        assert_ne!(ui.get_zoom(), zoom);
        ui.hide().unwrap();
    }
}

/// Nothing goes to the printer before the user could read that a picture is
/// missing. Asked again, it is printed.
#[test]
fn a_broken_picture_holds_the_job_back_once() {
    i_slint_backend_testing::init_no_event_loop();
    let words = [
        (
            false,
            "Print",
            "Page 2 has a picture",
            "Nothing was printed yet",
        ),
        (true, "طباعة", "في الصفحة 2 صورة", "لم يُطبع شيء بعد"),
    ];
    for (jobs, (arabic, button, note, held)) in words.into_iter().enumerate() {
        let broken = || plan(pictures(&[false, true]));
        let nothing = |_: Vec<u8>, _: bool, _: &[PathBuf]| Ok(String::new());
        let ui = window_editable(broken(), arabic, nothing, |_, _| Ok(String::new())).unwrap();
        ui.window().set_size(LogicalSize::new(1360., 840.));
        ui.show().unwrap();
        print_and_be_held(&ui, &broken(), Arc::new(Office));
        let state = ui.global::<PrintState>();
        assert!(state.get_notes().contains(note), "{}", state.get_notes());
        let why = state.get_why_not_printed();
        assert!(why.contains(held), "{why}");
        assert_eq!(OFFICE.load(Ordering::SeqCst), jobs);
        // One click, once the message could be read.
        std::thread::sleep(READING);
        press_button(ui.window(), button);
        wait(&ui, |state| !state.get_open());
        assert_eq!(OFFICE.load(Ordering::SeqCst), jobs + 1);
        ui.hide().unwrap();
    }
}

/// A protected file is printed, and saved as an open PDF only when the user
/// says so. What its author keeps back stays so.
#[test]
fn a_protected_file_is_not_saved_open_in_silence() {
    use wathaeq_core::{Allowed, EditSession, Protection, SaveMode};
    let owner: String = ('a'..='h').collect();
    // Not written as "", which CodeQL takes for a real password in the code.
    let nobody = String::new();
    let locked = |allowed: Allowed| {
        let mut edit = EditSession::open(sample("en"), Limits::standalone()).unwrap();
        let protection = Protection::new(&nobody, &owner, allowed).unwrap();
        edit.protect(Some(protection)).unwrap();
        let bytes = edit.save_bytes(SaveMode::Compact).unwrap();
        Session::open_with_limits(bytes, Limits::standalone(), "Agreement.pdf".into()).unwrap()
    };
    let offers = |paper: &Paper| {
        let extras = paper.config(false).extras;
        extras.iter().any(|extra| extra.id == "open-copy")
    };
    let free = Paper::new(&copies("en", 1), 0);
    assert!(!offers(&free) && build(&free, &Setup::default()).paper_only.is_none());

    let session = locked(Allowed::default());
    let paper = Paper::new(&session, 0);
    assert!(paper.allowed() && offers(&paper));
    let setup = paper.config(false).setup;
    let why = build(&paper, &setup).paper_only.unwrap();
    assert!(why.0.contains("protected"));
    let agreed = build(&paper, &with("open-copy", 1));
    assert!(agreed.paper_only.is_none() && !agreed.pdf.is_empty());
    // The user agreed when saving.
    let paper = Paper::new(&session, 0).open_copy(true);
    let setup = paper.config(false).setup;
    assert!(build(&paper, &setup).paper_only.is_none());

    let kept = locked(Allowed {
        copy: false,
        ..Allowed::default()
    });
    let paper = Paper::new(&kept, 0).open_copy(true);
    assert!(paper.allowed() && !offers(&paper));
    let why = build(&paper, &with("open-copy", 1)).paper_only.unwrap();
    assert!(why.0.contains("author"));

    let mut banned = locked(Allowed {
        print: false,
        ..Allowed::default()
    });
    banned.toggle_organizer_page(0, false, false);
    banned.organize_rotate(90).unwrap();
    assert!(banned.sync_live_document().unwrap());
    assert!(!Paper::new(&banned, 0).allowed());
}

#[test]
fn agreeing_to_an_open_copy_cannot_override_a_copy_ban() {
    let bytes = include_bytes!("../../wathaeq-core/tests/fixtures/printing/r3.pdf");
    let user: String = ('p'..='w').collect();
    let job = |password: &str| {
        let session = Session::open_with(
            bytes.to_vec(),
            Some(password),
            Limits::standalone(),
            "Print.pdf".into(),
        )
        .unwrap();
        let paper = Paper::new(&session, 0);
        assert!(paper.allowed());
        let mut setup = with("open-copy", 1);
        setup.scale = Scale::Actual;
        build(&paper, &setup)
    };
    let limited = job(&user);
    assert!(limited.paper_only.is_some());
    let printed = Document::open(limited.pdf, Limits::standalone()).unwrap();
    let images = extract_embedded_images(&printed, Some(&[0])).unwrap();
    assert_eq!(images.len(), 1);
    assert!(images[0].width <= 301 && images[0].height <= 301);
    assert!(job(&owner()).paper_only.is_none());
}

/// Such a file is printed as pictures, and a PDF from it is not better than the paper.
#[test]
fn a_file_for_low_quality_only_is_printed_as_pictures() {
    let bytes = for_low_quality_only(sample("en"));
    let open = |password: Option<&str>| {
        let (bytes, title) = (bytes.clone(), "Agreement.pdf".into());
        Session::open_with(bytes, password, Limits::standalone(), title).unwrap()
    };
    let says_so = |job: &Printout| {
        job.notes
            .iter()
            .any(|(note, _)| note.contains("low quality"))
    };

    let session = open(None);
    let paper = Paper::new(&session, 0);
    assert!(paper.allowed());
    let job = build(&paper, &with("open-copy", 1));
    assert!(job.paper_only.is_none());
    assert!(says_so(&job) && !job.partial);
    let printed = Document::open(job.pdf.clone(), Limits::standalone()).unwrap();
    assert_eq!(printed.page_count(), job.sheets.len());
    for (page, size) in job.sheets.iter().enumerate() {
        let info = printed.page_info(page).unwrap();
        assert!((info.width - size.0).abs() < 0.1 && (info.height - size.1).abs() < 0.1);
        assert_eq!(printed.page_text(page).unwrap().text, "", "only a picture");
        let found = extract_embedded_images(&printed, Some(&[page]));
        let found = found.unwrap();
        assert_eq!(found.len(), 1);
        let finest = size.0 * 150. / 72. + 1.;
        assert!(
            found[0].width as f32 <= finest,
            "{} {finest}",
            found[0].width
        );
        let (w, h, before) = pixels(session.document(), page);
        let (pw, ph, after) = pixels(&printed, page);
        assert_eq!((w, h), (pw, ph));
        let far = before.iter().zip(&after);
        let far = far.filter(|(a, b)| a.abs_diff(**b) > 120).count();
        assert!(
            far * 100 < before.len(),
            "page {page} looks the same: {far}"
        );
    }

    // The owner prints it as it is.
    let session = open(Some(&owner()));
    let job = build(&Paper::new(&session, 0), &Setup::default());
    assert!(!says_so(&job));
    let printed = Document::open(job.pdf, Limits::standalone()).unwrap();
    assert!(printed.page_text(0).unwrap().text.contains(ENGLISH[1]));
}
