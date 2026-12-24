// SPDX-License-Identifier: MPL-2.0
//! Render a generated report through the normal PDF raster and viewer.
use i_slint_backend_testing::{TestingBackend, TestingBackendOptions};
use pdf_writer::{Content, Name, Pdf, Rect, Ref, Str};
use slint::{ComponentHandle, PhysicalSize, VecModel};
use std::{cell::RefCell, path::PathBuf, rc::Rc, time::Duration};
use wathaeq_core::{encode_png, Limits, SaveMode};
use wathaeq_slint::{new_window, Session};

#[path = "screenshots/visibility.rs"]
mod visibility;

fn report() -> Vec<u8> {
    sample("report", &[])
}

// The JPEG is an original, generated illustration for this fictional report.
fn sample(kind: &str, scan: &[u8]) -> Vec<u8> {
    let mut pdf = Pdf::new();
    let [catalog, pages, page, stream, font] = [1, 2, 3, 4, 5].map(Ref::new);
    pdf.catalog(catalog).pages(pages);
    pdf.pages(pages).kids([page]).count(1);
    if kind != "arabic" {
        pdf.type1_font(font).base_font(Name(b"Helvetica"));
    }
    {
        let mut p = pdf.page(page);
        p.media_box(Rect::new(0., 0., 612., 792.))
            .parent(pages)
            .contents(stream);
        let mut resources = p.resources();
        resources.fonts().pair(Name(b"F1"), font);
        resources.x_objects().pair(Name(b"Room"), Ref::new(6));
    }
    let mut c = Content::new();
    let scanned = kind == "scan";
    {
        let mut im = pdf.image_xobject(
            Ref::new(6),
            if scanned {
                scan
            } else {
                include_bytes!("library.jpg")
            },
        );
        if scanned {
            im.width(612).height(792);
        } else {
            im.width(300)
                .height(200)
                .filter(pdf_writer::Filter::DctDecode);
        }
        im.bits_per_component(8);
        im.color_space().device_rgb();
    }
    if scanned {
        c.transform([612., 0., 0., 792., 0., 0.])
            .x_object(Name(b"Room"));
    } else if kind == "overprint" {
        for [r, g, b] in [[0.07, 0.32, 0.58], [0., 0., 0.]] {
            c.set_fill_rgb(r, g, b)
                .begin_text()
                .set_font(Name(b"F1"), 32.)
                .next_line(60., 675.)
                .show(Str(b"Library"))
                .end_text();
        }
    } else if kind == "arabic" {
        c.save_state()
            .transform([180., 0., 0., 120., 60., 260.])
            .x_object(Name(b"Room"))
            .restore_state();
    } else if kind == "chart" {
        c.set_fill_rgb(0.10, 0.23, 0.36)
            .begin_text()
            .set_font(Name(b"F1"), 27.)
            .next_line(60., 675.)
            .show(Str(b"Loans by month"))
            .end_text();
        for (x, h, label) in [
            (70., 320., "January"),
            (234., 365., "February"),
            (398., 410., "March"),
        ] {
            c.set_fill_rgb(0.08, x / 900. + 0.25, 0.54)
                .rect(x, 150., 116., h)
                .fill_nonzero();
            c.begin_text()
                .set_font(Name(b"F1"), 16.)
                .next_line(x, 118.)
                .show(Str(label.as_bytes()))
                .end_text();
        }
    } else {
        let designed = kind == "designed";
        if kind == "cream" {
            c.set_fill_rgb(0.98, 0.95, 0.88)
                .rect(0., 0., 612., 792.)
                .fill_nonzero();
        } else if kind == "band" {
            c.set_fill_rgb(0.55, 0.78, 0.86)
                .rect(0., 712., 612., 80.)
                .fill_nonzero();
        }
        if kind == "mixed" {
            for (x, h) in [(386., 38.), (424., 52.), (462., 69.)] {
                c.set_fill_rgb(0.03, 0.54, 0.49)
                    .rect(x, 62., 26., h)
                    .fill_nonzero();
            }
        }
        if designed {
            c.set_fill_rgb(0.09, 0.18, 0.27)
                .rect(0., 0., 612., 792.)
                .fill_nonzero();
        } else {
            for (y, b) in [(420., 0.91), (389., 0.98), (358., 0.91)] {
                c.set_fill_rgb(0.81, b, 0.96)
                    .rect(52., y, 296., 30.)
                    .fill_nonzero();
            }
            c.set_fill_rgb(1., 0.91, 0.25)
                .rect(56., 517., 368., 19.)
                .fill_nonzero();
        }
        c.save_state()
            .transform([174., 0., 0., 116., 372., 352.])
            .x_object(Name(b"Room"))
            .restore_state();
        for (y, size, line) in [
        (112.,13.,"https://example.org/library"),
        (730., 12., "OASIS LIBRARY     /     COMMUNITY PROGRAMMES"),
        (675., 30., "First quarter review"),
        (640., 14., "January to March   |   Branch services"),
        (575., 19., "Evening opening hours"),
        (
            545.,
            13.,
            "Longer opening hours helped families visit after school and work.",
        ),
        (
            523.,
            13.,
            "Monthly loans grew by 28 percent between January and March.",
        ),
        (467., 19., "Books borrowed"),
        (430., 14., "January                         3,200"),
        (398., 14., "February                       3,650"),
        (366., 14., "March                           4,100"),
        (301., 19., "Reading workshops"),
        (
            270.,
            13.,
            "Eight workshops welcomed 240 students from local schools.",
        ),
        (
            248.,
            13.,
            "Each group took home a reading list and a free library card.",
        ),
        (190., 19., "Next quarter"),
        (
            160.,
            13.,
            "The mobile library will visit three schools each week from April.",
        ),
        (
            60.,
            11.,
            "Oasis Library     /     Quarterly bulletin                                         01",
        ),
    ] {
        if designed {c.set_fill_rgb(0.92,0.96,0.99);} else if kind == "band" && y == 730. {c.set_fill_rgb(1.,1.,1.);} else if y==112. {c.set_fill_rgb(0.02,0.24,0.74);} else if size > 15. {
            c.set_fill_rgb(0.06, 0.30, 0.34);
        } else {
            c.set_fill_rgb(0.12, 0.17, 0.22);
        }
        c.begin_text()
            .set_font(Name(b"F1"), size)
            .next_line(60., y)
            .show(Str(line.as_bytes()))
            .end_text();
    }
    }
    if kind == "arabic" {
        draw_arabic(&mut pdf, &mut c, font, ARABIC_LINES);
    }
    pdf.stream(stream, &c.finish());
    pdf.finish()
}

#[test]
#[ignore = "writes headless website PNGs to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        renderer_name: Some("software".into()),
        mock_time: true,
        threading: false,
    })))
    .unwrap();
    let session =
        Session::open_with_limits(report(), Limits::attachment(), "Oasis-Library.pdf".into())
            .unwrap();
    {
        let kind = "overprint";
        let mut test = Session::open(sample(kind, &[])).unwrap();
        let render = |s: &mut Session| s.raster_sync(0, 1., false).unwrap().to_rgba8().unwrap();
        let white = render(&mut test);
        for id in 1..=3 {
            test.set_reading_paper(id);
            let dark = render(&mut test);
            let theme = maktab_kit::paper::theme(id).unwrap();
            let mut black = 0;
            for (src, dst) in white
                .as_bytes()
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dark.as_bytes().as_chunks::<4>().0)
                .take(612 * 300)
            {
                if src[..3] == [0, 0, 0] {
                    black += 1;
                    assert_eq!(&dst[..3], &theme.text, "{kind}");
                }
            }
            assert!(black > 10, "{kind}");
        }
    }
    let original = session.save_edited_bytes(SaveMode::Compact).unwrap();
    visibility::check();
    let embedded = wathaeq_slint::ViewerWindow::new().unwrap();
    embedded.set_dark(true);
    let inactive = embedded.global::<wathaeq_slint::PageView>();
    inactive.invoke_choose(2);
    assert!(!inactive.get_available());
    assert_eq!(embedded.get_paper_mode(), 0);
    let ui = new_window().unwrap();
    let view = ui.global::<wathaeq_slint::PageView>();
    view.on_remember(|_| {});
    view.set_choice(-1);
    ui.set_doc_title("Oasis-Library.pdf".into());
    ui.set_pages(1);
    ui.set_zoom(0.9375);
    ui.set_paper_width(612.);
    ui.set_max_paper_width(612.);
    ui.set_paper_height(792.);
    ui.set_sizes(Rc::new(VecModel::from(session.page_metrics())).into());
    ui.set_versions(Rc::new(VecModel::from(vec![0, 0])).into());
    ui.set_marks(Rc::new(VecModel::from(vec![0])).into());
    let state = Rc::new(RefCell::new(session));
    let pdf = state.clone();
    ui.on_raster(move |page, scale, thumb, _| {
        pdf.borrow_mut()
            .raster_sync(page as usize, scale, thumb)
            .unwrap()
    });
    {
        let mut doc = state.borrow_mut();
        doc.select_all(0);
        let selected = doc.selected_text();
        let export = |d: &mut Session| {
            d.export_images(wathaeq_core::ImageFormat::Png, 96, false, false)
                .unwrap()
                .remove(0)
                .bytes
        };
        let baseline = export(&mut doc);
        let print = |s: &Session| {
            wathaeq_core::impose_for_print(s.document(), None, Default::default()).unwrap()
        };
        let printed = print(&doc);
        let copy = |s: &Session| {
            wathaeq_core::extract_embedded_images(s.document(), None)
                .unwrap()
                .remove(0)
                .bytes
        };
        let photo = copy(&doc);
        assert_eq!(photo.as_slice(), include_bytes!("library.jpg").as_slice());
        let pixels = |s: &mut Session| s.raster_sync(0, 1., false).unwrap().to_rgba8().unwrap();
        let white = pixels(&mut doc);
        for mode in 1..=3 {
            doc.set_reading_paper(mode);
            let dark = pixels(&mut doc);
            assert_ne!(&dark.as_bytes()[..3], &white.as_bytes()[..3]);
            assert_eq!(doc.selected_text(), selected);
            // Navy text on the marker must darken all three channels. A
            // light fringe would raise the blue channel above the band.
            let px = dark.as_bytes().as_chunks::<4>().0;
            // The three 30-point fills are separated by one source pixel.
            // Inspect both gaps independently, clear of the labels.
            let page = maktab_kit::paper::theme(mode).unwrap().page;
            for gap in [372, 403] {
                let i = gap * 612 + 300;
                assert_eq!(&px[i][..3], &page);
                assert_ne!(&px[i - 612][..3], &page);
                assert_ne!(&px[i + 612][..3], &page);
            }
            let band = px[260 * 612 + 58];
            assert!(band[0] > 200 && band[1] > 170 && band[2] < 160);
            let mut ink = 0;
            for y in 257..274 {
                for pixel in &px[y * 612 + 57..y * 612 + 423] {
                    assert!(pixel[2] <= band[2] + 1);
                    ink += usize::from(pixel[0] < 65);
                }
            }
            assert!(ink > 30);
            assert!(printed == print(&doc));
            assert!(photo == copy(&doc));
            for y in 326..438 {
                let start = (y * 612 + 374) * 4;
                assert!(
                    dark.as_bytes()[start..start + 170 * 4]
                        == white.as_bytes()[start..start + 170 * 4]
                );
            }
            assert!(original == doc.save_edited_bytes(SaveMode::Compact).unwrap());
            assert!(baseline == export(&mut doc));
            doc.set_reading_paper(0);
            assert!(white.as_bytes() == pixels(&mut doc).as_bytes());
        }
    }
    ui.window().set_size(PhysicalSize::new(1440, 900));
    ui.show().unwrap();
    for (lang, rtl) in [("ar", true), ("en", false)] {
        ui.set_rtl(rtl);
        for (theme, dark) in [("dark", true), ("light", false)] {
            ui.set_dark(dark);
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
            let shot = ui.window().take_snapshot().unwrap();
            assert_eq!((shot.width(), shot.height()), (1440, 900));
            // A window that nobody touches does not change by itself.
            i_slint_backend_testing::mock_elapsed_time(Duration::from_secs(1));
            assert!(shot.as_bytes() == ui.window().take_snapshot().unwrap().as_bytes());
            assert!(original == state.borrow().save_edited_bytes(SaveMode::Compact).unwrap());
            let png = encode_png(shot.width(), shot.height(), shot.as_bytes()).unwrap();
            std::fs::write(dir.join(format!("paper-report-{lang}-{theme}.png")), png).unwrap();
        }
    }

    use i_slint_backend_testing::ElementHandle;
    use slint::{
        platform::{Key, PointerEventButton, WindowEvent},
        LogicalPosition,
    };
    let scan: Vec<u8> = state
        .borrow_mut()
        .raster_sync(0, 1., false)
        .unwrap()
        .to_rgba8()
        .unwrap()
        .as_bytes()
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| [p[0], p[1], p[2]])
        .collect();
    let shot = |lang: &str, name: &str| {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(10));
        let pixels = ui.window().take_snapshot().unwrap();
        let png = encode_png(pixels.width(), pixels.height(), pixels.as_bytes()).unwrap();
        std::fs::write(dir.join(format!("paper-{lang}-{name}.png")), png).unwrap();
    };
    ui.set_dark(true);
    for (lang, rtl) in [("ar", true), ("en", false)] {
        ui.set_rtl(rtl);
        *state.borrow_mut() = Session::open(report()).unwrap();
        for (id, name) in [
            (-1, "white"),
            (1, "graphite"),
            (2, "slate"),
            (3, "warm-charcoal"),
        ] {
            view.set_choice(id);
            state.borrow_mut().set_reading_paper(id.max(0));
            ui.set_versions(Rc::new(VecModel::from(vec![id, id])).into());
            shot(lang, name);
        }
        let button = PointerEventButton::Left;
        let el = ElementHandle::find_by_accessible_label(
            &ui,
            if rtl {
                "عرض الصفحة"
            } else {
                "Page view"
            },
        )
        .next()
        .unwrap();
        let p = el.absolute_position();
        let size = el.size();
        let position = LogicalPosition::new(p.x + size.width * 0.5, p.y + size.height * 0.5);
        let send = |e| ui.window().dispatch_event(e);
        send(WindowEvent::PointerMoved { position });
        send(WindowEvent::PointerPressed { position, button });
        send(WindowEvent::PointerReleased { position, button });
        shot(lang, "menu");
        send(WindowEvent::KeyPressed {
            text: Key::Escape.into(),
        });
        send(WindowEvent::KeyReleased {
            text: Key::Escape.into(),
        });
        for (i, kind) in ["scan", "designed", "chart", "mixed", "arabic"]
            .into_iter()
            .enumerate()
        {
            let mut doc = Session::open(sample(kind, &scan)).unwrap();
            let raster = |d: &mut Session| d.raster_sync(0, 1., false).unwrap().to_rgba8().unwrap();
            let source = raster(&mut doc);
            if i >= 2 {
                *state.borrow_mut() = Session::open(sample(kind, &scan)).unwrap();
                view.set_choice(-1);
                ui.set_versions(Rc::new(VecModel::from(vec![20 + i as i32; 2])).into());
                shot(lang, &format!("{kind}-white"));
            }
            for id in 1..=3 {
                doc.set_reading_paper(id);
                let mapped = raster(&mut doc);
                assert_eq!(source.as_bytes() == mapped.as_bytes(), i < 2, "{kind} {id}");
                if i >= 2 {
                    assert_eq!(
                        &mapped.as_bytes()[..3],
                        &maktab_kit::paper::theme(id).unwrap().page
                    );
                }
            }
            view.set_choice(1);
            doc.set_reading_paper(1);
            if kind == "arabic" {
                let scaled = doc
                    .raster_sync(0, 0.9375, false)
                    .unwrap()
                    .to_rgba8()
                    .unwrap();
                let offset = (499 * scaled.width() as usize + 112) * 4;
                assert_eq!(
                    &scaled.as_bytes()[offset..offset + 3],
                    &maktab_kit::paper::THEMES[0].page
                );
            }
            *state.borrow_mut() = doc;
            ui.set_versions(Rc::new(VecModel::from(vec![i as i32 + 4; 2])).into());
            shot(lang, kind);
        }
        // What stays and what turns, in each dark colour.
        for (i, (kind, turns)) in [
            ("cream", true),
            ("scan", false),
            ("designed", false),
            ("band", true),
        ]
        .into_iter()
        .enumerate()
        {
            for (id, name) in [
                (-1, "white"),
                (1, "graphite"),
                (2, "slate"),
                (3, "warm-charcoal"),
            ] {
                let mut doc = Session::open(sample(kind, &scan)).unwrap();
                let raster =
                    |d: &mut Session| d.raster_sync(0, 1., false).unwrap().to_rgba8().unwrap();
                let source = raster(&mut doc);
                view.set_choice(id);
                doc.set_reading_paper(id.max(0));
                let same = source.as_bytes() == raster(&mut doc).as_bytes();
                assert_eq!(same, id < 0 || !turns, "{kind} {name}");
                *state.borrow_mut() = doc;
                let version = 40 + 5 * i as i32 + id;
                ui.set_versions(Rc::new(VecModel::from(vec![version; 2])).into());
                shot(lang, &format!("{kind}-page-{name}"));
            }
        }
    }
}

#[cfg(feature = "test-probe")]
#[test]
fn cached_repaints_skip_mapping() {
    let mut doc = Session::open(sample("mixed", &[])).unwrap();
    doc.set_reading_paper(1);
    for thumbnail in [false, true] {
        let before = wathaeq_slint::mapping_count();
        let scale = if thumbnail { 0.25 } else { 1.0 };
        let first = doc.raster_sync(0, scale, thumbnail).unwrap();
        assert_eq!(wathaeq_slint::mapping_count(), before + 1);
        for _ in 0..3 {
            let cached = doc.raster_sync(0, scale, thumbnail).unwrap();
            assert_eq!(first.size(), cached.size());
            assert_eq!(wathaeq_slint::mapping_count(), before + 1);
        }
    }
}

// Fresh session per render, including text extraction. Alternate which mode
// goes first and discard four warm-up pairs. Compare relative costs so a
// change in runner speed does not consume a fixed millisecond budget.
#[test]
#[ignore = "release benchmark run separately from the website snapshots"]
fn cold_raster_timing() {
    use std::time::Instant;
    let bytes = sample("mixed", &[]);
    let mut pairs = Vec::with_capacity(40);
    #[cfg(feature = "test-probe")]
    let mut stages = [Vec::new(), Vec::new()];
    for i in 0..44 {
        let mut times = [Duration::ZERO; 2];
        for mode in [i % 2, 1 - i % 2] {
            let mut doc = Session::open(bytes.clone()).unwrap();
            doc.set_reading_paper(mode);
            let start = Instant::now();
            let page = doc.raster_sync(0, 3., false).unwrap();
            times[mode as usize] = start.elapsed();
            #[cfg(feature = "test-probe")]
            if i >= 4 {
                stages[mode as usize].push(wathaeq_slint::last_raster_stages());
            }
            assert_eq!((page.size().width, page.size().height), (1836, 2376));
            let pixels = page.to_rgba8().unwrap();
            let expected = maktab_kit::paper::theme(mode).map_or([255; 3], |p| p.page);
            assert_eq!(pixels.as_bytes()[..3], expected);
        }
        if i >= 4 {
            pairs.push(times);
        }
    }
    let median = |mut samples: Vec<f64>| {
        samples.sort_unstable_by(f64::total_cmp);
        let mid = samples.len() / 2;
        (samples[mid - 1] + samples[mid]) / 2.
    };
    let ms = |mode: usize| {
        median(
            pairs
                .iter()
                .map(|p| p[mode].as_secs_f64() * 1000.)
                .collect(),
        )
    };
    #[cfg(feature = "test-probe")]
    for (mode, labels) in [
        &["white render", "white copy"][..],
        &["Graphite render", "Graphite copy", "Graphite map"][..],
    ]
    .iter()
    .enumerate()
    {
        for (index, label) in labels.iter().enumerate() {
            let value = median(
                stages[mode]
                    .iter()
                    .map(|sample| sample[index].as_secs_f64() * 1000.)
                    .collect(),
            );
            println!("{label} median {value:.3} ms");
        }
    }
    let white = ms(0);
    let dark = ms(1);
    let ratio = dark / white;
    let difference = dark - white;
    let result = format!(
        "1836×2376 cold raster. White {:.3} ms, Graphite {:.3} ms, median ratio {ratio:.3}, difference {difference:+.3} ms",
        white, dark
    );
    println!("{result}");
    if let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("paper-timing.txt"), &result).unwrap();
    }
    // Time mapping against the render of the very same Graphite frame.
    // This excludes buffer allocation and copy costs, which can otherwise
    // hide a slower map. CI map/render ratios are about 0.6 on macOS and
    // 0.35 on Windows for this fixture. Linux runners come in two speeds: the
    // render takes about 15 ms (0.24) or 5 ms (0.48), the map 2 ms on the latter.
    #[cfg(feature = "test-probe")]
    {
        let map_ratio = median(
            stages[1]
                .iter()
                .map(|s| s[2].div_duration_f64(s[0]))
                .collect(),
        );
        let budget = if cfg!(target_os = "macos") {
            0.80
        } else if cfg!(target_os = "windows") {
            0.50
        } else if median(stages[1].iter().map(|s| s[0].as_secs_f64()).collect()) < 0.008 {
            0.65
        } else {
            0.375
        };
        println!("Graphite median map/render {map_ratio:.3}, budget {budget:.3}");
        assert!(
            map_ratio <= budget,
            "{result}\nmap/render {map_ratio:.3} exceeds {budget:.3}"
        );
    }
    // Keep an end-to-end guard for regressions outside the map stage.
    // Observed cold medians reach 1.53x on the macOS runners.
    assert!(
        ratio <= 1.60,
        "{result}\n[white, graphite] samples: {pairs:?}"
    );
}

const ARABIC_LINES: &[(f32, f32, &str)] = &[
    (52., 27., "مكتبة الواحة"),
    (104., 20., "تقرير الربع الأول"),
    (
        161.,
        16.,
        "ازدادت زيارات المكتبة بعد تمديد ساعات العمل مساءً.",
    ),
    (195., 16., "شارك مئتان وأربعون طالبًا في ثماني ورش للقراءة."),
    (260., 20., "إعارة الكتب"),
    (311., 16., "في يناير أعرنا ثلاثة آلاف ومئتي كتاب."),
    (345., 16., "وفي مارس تجاوز عدد الكتب المعارة أربعة آلاف."),
    (425., 19., "مكتبتنا المتنقلة"),
    (466., 15., "نزور ثلاث مدارس كل أسبوع."),
    (578., 20., "الخطوة القادمة"),
    (628., 16., "نفتح باب التسجيل في ورش القراءة مطلع أبريل."),
];

// Shape the test document independently of the production overlay writer.
// Identity-H maps the positioned glyph ids to the original, embedded TTF.
fn draw_arabic(pdf: &mut Pdf, c: &mut Content, font: Ref, lines: &[(f32, f32, &str)]) {
    use pdf_writer::types::{CidFontType, FontFlags, SystemInfo};
    let bytes = include_bytes!("NotoNaskhArabic.ttf");
    let face = harfrust::FontRef::new(bytes).unwrap();
    let data = harfrust::ShaperData::new(&face);
    let shaper = data.shaper(&face).build();
    let name = Name(b"NotoNaskhArabic-Regular");
    let [cid, descriptor, file] = [7, 8, 9].map(Ref::new);
    pdf.type0_font(font)
        .base_font(name)
        .encoding_predefined(Name(b"Identity-H"))
        .descendant_font(cid);
    pdf.cid_font(cid)
        .subtype(CidFontType::Type2)
        .base_font(name)
        .system_info(SystemInfo {
            registry: Str(b"Adobe"),
            ordering: Str(b"Identity"),
            supplement: 0,
        })
        .font_descriptor(descriptor)
        .cid_to_gid_map_predefined(Name(b"Identity"));
    pdf.font_descriptor(descriptor)
        .name(name)
        .flags(FontFlags::SYMBOLIC)
        .bbox(Rect::new(-650., -650., 2500., 1500.))
        .ascent(1069.)
        .descent(-634.)
        .cap_height(700.)
        .italic_angle(0.)
        .stem_v(80.)
        .font_file2(file);
    pdf.stream(file, bytes)
        .pair(Name(b"Length1"), bytes.len() as i32);
    for &(margin, size, text) in lines {
        let mut buffer = harfrust::UnicodeBuffer::new();
        buffer.push_str(text);
        buffer.guess_segment_properties();
        let line = shaper.shape(buffer, Default::default());
        let scale = size / shaper.units_per_em() as f32;
        let mut x = 560.
            - scale
                * line
                    .glyph_positions()
                    .iter()
                    .map(|p| p.x_advance)
                    .sum::<i32>() as f32;
        if size >= 19. {
            c.set_fill_rgb(0.04, 0.32, 0.38);
        } else {
            c.set_fill_rgb(0.10, 0.16, 0.25);
        }
        c.begin_text().set_font(Name(b"F1"), size);
        for (info, pos) in line.glyph_infos().iter().zip(line.glyph_positions()) {
            assert_ne!(info.glyph_id, 0);
            let glyph = (info.glyph_id as u16).to_be_bytes();
            c.set_text_matrix([
                1.,
                0.,
                0.,
                1.,
                x + pos.x_offset as f32 * scale,
                792. - margin - size + pos.y_offset as f32 * scale,
            ])
            .show(Str(&glyph));
            x += pos.x_advance as f32 * scale;
        }
        c.end_text();
    }
}
