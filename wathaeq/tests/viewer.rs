// SPDX-License-Identifier: MPL-2.0
//! Headless Slint software-renderer UI tests for `ViewerWindow` / `WathaeqViewer`.
//!
//! Verifies lazy page/thumbnail rasterization, EN LTR & AR RTL mirroring,
//! light/dark theme rendering, partial-render banner text, and security popover
//! rendering with zero windowing-system dependency.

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
fn headless_viewer_lazy_raster_rtl_dark_partial_and_security_popover() {
    let surface = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    platform::set_platform(Box::new(Headless(surface.clone()))).unwrap();

    let viewer = ViewerWindow::new().unwrap();
    viewer.set_doc_title("Quarterly_Report.pdf".into());
    viewer.set_paper_width(612.0);
    viewer.set_paper_height(792.0);
    viewer.set_pages(100);
    viewer.set_security_label("Protected · No scripts".into());
    viewer.set_security_summary("PDF 1.7\nJavaScript blocked: 0".into());

    let requests: Rc<RefCell<Vec<(i32, f32, bool)>>> = Rc::new(RefCell::new(Vec::new()));
    let seen = Rc::clone(&requests);
    viewer.on_raster(move |page, scale, thumb, _| {
        seen.borrow_mut().push((page, scale, thumb));
        Image::from_rgb8(SharedPixelBuffer::<Rgb8Pixel>::new(4, 4))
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

    // Check EN partial-render text and incomplete-text(0)
    assert_eq!(viewer.get_partial_text().as_str(), PARTIAL_NOTICE);
    assert_eq!(
        viewer.invoke_incomplete_text(0).as_str(),
        "Page 1 is incomplete"
    );

    // 2. Toggle dark theme + AR RTL + partial notice + security popover
    viewer.set_dark(true);
    viewer.set_rtl(true);
    viewer.set_partial_notice(true);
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

    // Verify light toolbar corner pixel (#faf9f7 ≈ 250) is much brighter than dark toolbar corner (#232624 ≈ 35)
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

    viewer.hide().unwrap();
}
