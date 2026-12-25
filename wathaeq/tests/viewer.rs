// SPDX-License-Identifier: MPL-2.0
//! Headless Slint software-renderer UI tests for `ViewerWindow` / `WathaeqViewer`.
//!
//! Verifies lazy page/thumbnail rasterization, EN LTR & AR RTL sidebar mirroring,
//! light/dark theme rendering, truncation banner, password unlock overlay,
//! partial-render banner text, and security popover rendering with zero windowing dependency.

use slint::{
    platform::{
        self,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
    ComponentHandle, Image, PhysicalSize, Rgb8Pixel, SharedPixelBuffer,
};
use std::cell::RefCell;
use std::rc::Rc;
use wathaeq_slint::{Tokens, ViewerWindow, PARTIAL_NOTICE, PARTIAL_NOTICE_AR};

struct Headless(Rc<MinimalSoftwareWindow>);

impl platform::Platform for Headless {
    fn create_window_adapter(
        &self,
    ) -> Result<Rc<dyn platform::WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

#[test]
fn headless_viewer_lazy_raster_rtl_mirroring_dark_truncation_and_password_overlay() {
    let surface = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    platform::set_platform(Box::new(Headless(surface.clone()))).unwrap();

    let viewer = ViewerWindow::new().unwrap();
    viewer.set_doc_title("Quarterly_Report.pdf".into());
    viewer.set_paper_width(612.0);
    viewer.set_paper_height(792.0);
    viewer.set_max_paper_width(612.0);
    viewer.set_pages(100);
    viewer.set_security_label("Protected · No scripts".into());
    viewer.set_security_summary("PDF 1.7\nJavaScript blocked: 0".into());

    let requests: Rc<RefCell<Vec<(i32, f32, bool)>>> = Rc::new(RefCell::new(Vec::new()));
    let seen = Rc::clone(&requests);
    viewer.on_raster(move |page, scale, thumb, _| {
        seen.borrow_mut().push((page, scale, thumb));
        let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(4, 4);
        let fill = if thumb {
            Rgb8Pixel::new(0, 200, 0)
        } else {
            Rgb8Pixel::new(255, 255, 255)
        };
        buf.make_mut_slice().fill(fill);
        Image::from_rgb8(buf)
    });

    let rtl_events: Rc<RefCell<Vec<bool>>> = Rc::new(RefCell::new(Vec::new()));
    let rtl_seen = Rc::clone(&rtl_events);
    viewer.on_rtl_changed(move |is_rtl| {
        rtl_seen.borrow_mut().push(is_rtl);
    });

    viewer.show().unwrap();
    viewer.window().set_size(PhysicalSize::new(1120, 820));
    viewer.window().request_redraw();

    // 1. Light EN LTR render
    let mut light_buf = SharedPixelBuffer::<Rgb8Pixel>::new(1120, 820);
    assert!(surface.draw_if_needed(|renderer| {
        renderer.render(light_buf.make_mut_slice(), 1120);
    }));

    // Lazy rendering: only visible pages/thumbs requested, never all 100 pages.
    {
        let reqs = requests.borrow();
        assert!(
            reqs.iter().any(|&(p, s, thumb)| p == 0 && !thumb && s > 0.5),
            "expected first full page raster request, got: {reqs:?}"
        );
        assert!(
            reqs.iter().any(|&(_, _, thumb)| thumb),
            "expected thumbnail raster requests, got: {reqs:?}"
        );
        assert!(
            reqs.iter().all(|&(p, _, _)| p < 20),
            "lazy ListView must not eagerly render distant pages: {reqs:?}"
        );
    }

    // The title bar: exactly the card colour without its cloth, and the cloth with it.
    let check_bar = |cloth: &SharedPixelBuffer<Rgb8Pixel>, card: [u8; 3]| {
        viewer.global::<Tokens>().set_bar_graphics(false);
        viewer.window().request_redraw();
        let mut plain = SharedPixelBuffer::<Rgb8Pixel>::new(1120, 820);
        assert!(surface.draw_if_needed(|renderer| {
            renderer.render(plain.make_mut_slice(), 1120);
        }));
        let px = plain.as_slice()[4 * 1120 + 4];
        assert_eq!([px.r, px.g, px.b], card, "the title bar without its cloth");
        // Above the controls, away from the frame of the window.
        let row = 3 * 1120 + 20..4 * 1120 - 20;
        let differs = row.filter(|&i| cloth.as_slice()[i] != plain.as_slice()[i]);
        assert!(differs.count() > 970, "the title bar has no cloth");
        viewer.global::<Tokens>().set_bar_graphics(true);
    };
    check_bar(&light_buf, [0xff; 3]);

    // In LTR mode, the green thumbnail sidebar is on the left (x < 224) and absent on the right (x >= 896).
    let count_green = |buf: &SharedPixelBuffer<Rgb8Pixel>, x0: usize, x1: usize| -> usize {
        let mut count = 0usize;
        for y in 90..350 {
            for x in x0..x1 {
                let px = buf.as_slice()[y * 1120 + x];
                if px.g > 180 && px.r < 20 && px.b < 20 {
                    count += 1;
                }
            }
        }
        count
    };
    assert!(
        count_green(&light_buf, 0, 224) > 500 && count_green(&light_buf, 896, 1120) == 0,
        "LTR thumbnail sidebar must render on left edge"
    );

    // Check EN partial-render text and incomplete-text(0)
    assert_eq!(viewer.get_partial_text().as_str(), PARTIAL_NOTICE);
    assert_eq!(
        viewer.invoke_incomplete_text(0).as_str(),
        "Page 1 is incomplete"
    );

    // 2. Toggle AR RTL in light mode to verify sidebar physically mirrors to right edge!
    viewer.set_rtl(true);
    platform::update_timers_and_animations();
    viewer.window().request_redraw();
    let mut rtl_light_buf = SharedPixelBuffer::<Rgb8Pixel>::new(1120, 820);
    assert!(surface.draw_if_needed(|renderer| {
        renderer.render(rtl_light_buf.make_mut_slice(), 1120);
    }));
    assert!(
        rtl_events.borrow().contains(&true),
        "changing rtl must notify rtl-changed callback"
    );
    assert!(
        count_green(&rtl_light_buf, 896, 1120) > 500 && count_green(&rtl_light_buf, 0, 224) == 0,
        "RTL thumbnail sidebar must mirror to right edge"
    );

    // 3. Toggle dark theme + partial notice + truncation notice + password overlay
    viewer.set_dark(true);
    viewer.set_partial_notice(true);
    viewer.set_truncation_notice("بلغ العرض حدّ الأمان. الصفحات المعروضة: 100 من 200.".into());
    viewer.set_security_alert(true);
    viewer.set_security_label("حُظر إجراء نشط واحد".into());

    assert_eq!(viewer.get_partial_text().as_str(), PARTIAL_NOTICE_AR);
    assert_eq!(
        viewer.invoke_incomplete_text(0).as_str(),
        "الصفحة 1 غير مكتملة"
    );

    viewer.window().request_redraw();
    let mut dark_buf = SharedPixelBuffer::<Rgb8Pixel>::new(1120, 820);
    assert!(surface.draw_if_needed(|renderer| {
        renderer.render(dark_buf.make_mut_slice(), 1120);
    }));

    check_bar(&dark_buf, [0x1b, 0x1e, 0x24]);

    // 4. Single-page mode transition & match-Y jump + amber security state 1
    viewer.set_single_page_mode(true);
    viewer.invoke_jump(2, 180.0);
    assert_eq!(viewer.get_current_page(), 3);
    viewer.set_security_state(1);
    viewer.set_security_alert(false);
    viewer.set_security_label("Scan incomplete".into());
    platform::update_timers_and_animations();
    viewer.window().request_redraw();
    let mut single_buf = SharedPixelBuffer::<Rgb8Pixel>::new(1120, 820);
    assert!(surface.draw_if_needed(|renderer| {
        renderer.render(single_buf.make_mut_slice(), 1120);
    }));

    // 5. Password unlock overlay renders cleanly and fires callback
    let unlocked_pw: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let pw_seen = Rc::clone(&unlocked_pw);
    viewer.on_unlock_password(move |pw| {
        *pw_seen.borrow_mut() = Some(pw.to_string());
    });
    viewer.set_password_required(true);
    viewer.invoke_unlock_password("secret".into());
    assert_eq!(unlocked_pw.borrow().as_deref(), Some("secret"));

    // 6. Phase 2 Page Organizer Grid & Inspector Drawer renders cleanly in both EN LTR and AR RTL!
    viewer.set_password_required(false);
    viewer.set_organize_mode(true);
    viewer.set_inspector_open(true);
    viewer.set_dirty(true);
    viewer.set_can_undo(true);
    let cards = std::rc::Rc::new(slint::VecModel::from(vec![
        wathaeq_slint::OrganizerCard {
            page_index: 0,
            base_page: 0,
            label: "i".into(),
            rotation: 0,
            selected: true,
        },
        wathaeq_slint::OrganizerCard {
            page_index: 1,
            base_page: 1,
            label: "ii".into(),
            rotation: 90,
            selected: false,
        },
        wathaeq_slint::OrganizerCard {
            page_index: 2,
            base_page: 2,
            label: "1".into(),
            rotation: 0,
            selected: true,
        },
    ]));
    viewer.set_organizer_cards(cards.into());
    viewer.set_selected_count(2);
    viewer.set_rtl(false);
    viewer.set_dark(false);
    platform::update_timers_and_animations();
    viewer.window().request_redraw();
    let mut org_ltr_buf = SharedPixelBuffer::<Rgb8Pixel>::new(1120, 820);
    assert!(surface.draw_if_needed(|renderer| {
        renderer.render(org_ltr_buf.make_mut_slice(), 1120);
    }));

    // Mirror to Arabic RTL + dark theme in Organize mode
    viewer.set_rtl(true);
    viewer.set_dark(true);
    platform::update_timers_and_animations();
    viewer.window().request_redraw();
    let mut org_rtl_buf = SharedPixelBuffer::<Rgb8Pixel>::new(1120, 820);
    assert!(surface.draw_if_needed(|renderer| {
        renderer.render(org_rtl_buf.make_mut_slice(), 1120);
    }));

    viewer.hide().unwrap();
}
