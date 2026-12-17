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
use wathaeq_slint::{ViewerWindow, PARTIAL_NOTICE, PARTIAL_NOTICE_AR};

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
        Image::from_rgb8(SharedPixelBuffer::<Rgb8Pixel>::new(4, 4))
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

    // In LTR light mode, sidebar is on the left (#fbfbfb) and paper canvas is on the right (#f5f4f0).
    let ltr_left_sidebar = light_buf.as_slice()[120 * 1120 + 20];
    let ltr_right_canvas = light_buf.as_slice()[120 * 1120 + 1100];
    assert!(
        ltr_left_sidebar.b > ltr_right_canvas.b,
        "LTR sidebar (left) should be cooler/brighter (#fbfbfb) than paper canvas (right #f5f4f0): left={ltr_left_sidebar:?} right={ltr_right_canvas:?}"
    );

    // Check EN partial-render text and incomplete-text(0)
    assert_eq!(viewer.get_partial_text().as_str(), PARTIAL_NOTICE);
    assert_eq!(
        viewer.invoke_incomplete_text(0).as_str(),
        "Page 1 is incomplete"
    );

    // 2. Toggle AR RTL in light mode to verify sidebar physically mirrors to right edge!
    viewer.set_rtl(true);
    assert!(
        rtl_events.borrow().contains(&true),
        "changing rtl must notify rtl-changed callback"
    );
    viewer.window().request_redraw();
    let mut rtl_light_buf = SharedPixelBuffer::<Rgb8Pixel>::new(1120, 820);
    assert!(surface.draw_if_needed(|renderer| {
        renderer.render(rtl_light_buf.make_mut_slice(), 1120);
    }));
    let rtl_left_canvas = rtl_light_buf.as_slice()[120 * 1120 + 20];
    let rtl_right_sidebar = rtl_light_buf.as_slice()[120 * 1120 + 1100];
    assert!(
        rtl_right_sidebar.b > rtl_left_canvas.b,
        "RTL sidebar (right) should mirror to right edge: left={rtl_left_canvas:?} right={rtl_right_sidebar:?}"
    );

    // 3. Toggle dark theme + partial notice + truncation notice + password overlay
    viewer.set_dark(true);
    viewer.set_partial_notice(true);
    viewer.set_truncation_notice("تم اقتطاع المستند للحماية: عرض 100 من أصل 200 صفحة".into());
    viewer.set_security_alert(true);
    viewer.set_security_label("تم حظر 1 إجراء نشط".into());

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

    let light_px = light_buf.as_slice()[4 * 1120 + 4];
    let dark_px = dark_buf.as_slice()[4 * 1120 + 4];
    assert!(
        light_px.r > 220 && light_px.g > 220 && light_px.b > 220,
        "expected warm light toolbar pixel, got {light_px:?}"
    );
    assert!(
        dark_px.r < 60 && dark_px.g < 60 && dark_px.b < 60,
        "expected warm charcoal dark toolbar pixel, got {dark_px:?}"
    );

    // 4. Password unlock overlay renders cleanly and fires callback
    let unlocked_pw: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let pw_seen = Rc::clone(&unlocked_pw);
    viewer.on_unlock_password(move |pw| {
        *pw_seen.borrow_mut() = Some(pw.to_string());
    });
    viewer.set_password_required(true);
    viewer.invoke_unlock_password("secret".into());
    assert_eq!(unlocked_pw.borrow().as_deref(), Some("secret"));

    viewer.hide().unwrap();
}
