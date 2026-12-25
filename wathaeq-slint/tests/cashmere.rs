// SPDX-License-Identifier: MPL-2.0
//! The title bar lies on Wathaeq's cashmere, in both themes and directions, and the
//! cloth ends with the bar. Alone in its file, for the renderer.
use i_slint_backend_testing::{TestingBackend, TestingBackendOptions};
use maktab_kit::graphic::check_cover;
use slint::platform::WindowEvent;
use slint::{ComponentHandle, Image, LogicalSize, Rgba8Pixel, SharedPixelBuffer};
use std::{path::Path, time::Duration};
use wathaeq_slint::{new_window, Tokens, ViewerWindow};

/// The cloth as the Kit ships it, for screens at this many percent.
fn cloth(dark: bool, percent: usize) -> Image {
    let theme = if dark { "dark" } else { "light" };
    let file = format!("cashmere/wathaeq-{theme}-{percent}.jpg");
    Image::load_from_path(&Path::new(env!("MAKTAB_KIT_UI")).join(file)).unwrap()
}

/// The window as it is drawn, with the cloth or without it.
fn drawn(ui: &ViewerWindow, graphics: bool) -> SharedPixelBuffer<Rgba8Pixel> {
    ui.global::<Tokens>().set_bar_graphics(graphics);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
    ui.window().take_snapshot().unwrap()
}

#[test]
fn the_bar_can_be_read_on_every_picture() {
    for dark in [false, true] {
        for percent in [100, 125, 150, 175, 200] {
            let least = check_cover(&cloth(dark, percent), dark)
                .unwrap_or_else(|e| panic!("dark {dark}, {percent}%: {e}"));
            assert!(least.text >= 4.5 && least.marks >= 3., "{least:?}");
        }
    }
}

#[test]
fn the_title_bar_is_drawn_on_the_cloth() {
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: true,
        threading: false,
        renderer_name: Some("software".into()),
    })))
    .unwrap();
    let ui = new_window().unwrap();
    ui.set_doc_title("Report.pdf".into());
    ui.show().unwrap();
    for scale in [1, 2] {
        let size = LogicalSize::new(1440., 900.);
        let scale_factor = scale as f32;
        let window = ui.window();
        window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
        window.set_size(size.to_physical(scale_factor));
        window.dispatch_event(WindowEvent::Resized { size });
        for (rtl, dark) in [(false, false), (false, true), (true, false), (true, true)] {
            let name = format!("rtl {rtl}, dark {dark}, {scale}x");
            let tokens = ui.global::<Tokens>();
            tokens.set_rtl(rtl);
            tokens.set_dark(dark);
            let (plain, shot) = (drawn(&ui, false), drawn(&ui, true));
            let wide = shot.width() as usize;
            assert_eq!(wide, 1440 * scale, "{name}");
            let cloth = cloth(dark, 100 * scale).to_rgba8().unwrap();
            let cloth_wide = cloth.width() as usize;
            // The cloth starts where reading starts.
            let from = if rtl { cloth_wide - wide } else { 0 };

            // Between the frame of the window and the controls there is only
            // the bar: the colour of a card, or the cloth.
            let card = plain.as_slice()[2 * scale * wide + wide / 2];
            let mut covered = 0;
            for y in 2 * scale..4 * scale {
                for x in 12 * scale..wide - 12 * scale {
                    let at = y * wide + x;
                    assert_eq!(plain.as_slice()[at], card, "{name}: plain at {x}, {y}");
                    let (is, want) = (
                        shot.as_slice()[at],
                        cloth.as_slice()[y * cloth_wide + from + x],
                    );
                    let near = |a: u8, b: u8| a.abs_diff(b) <= 2;
                    assert!(
                        near(is.r, want.r) && near(is.g, want.g) && near(is.b, want.b),
                        "{name}: {is:?} and not {want:?} at {x}, {y}"
                    );
                    covered += usize::from(is != card);
                }
            }
            let all = 2 * scale * (wide - 24 * scale);
            assert!(covered * 10 > all * 9, "{name}: {covered} of {all}");

            // What is under the bar does not change.
            let below = 40 * scale * wide..100 * scale * wide;
            assert!(
                shot.as_slice()[below.clone()] == plain.as_slice()[below],
                "{name}: the cloth shows under the bar"
            );

            // No icon keeps the quiet ink it has without the cloth. The command
            // field in the middle has a surface of its own. At 2x a stroke has
            // whole pixels.
            if scale == 2 {
                let quiet = tokens.get_ink_body();
                let quiet = [quiet.red(), quiet.green(), quiet.blue()];
                let count = |shot: &SharedPixelBuffer<Rgba8Pixel>| {
                    let bar = shot.as_slice()[..39 * scale * wide].iter().enumerate();
                    bar.filter(|(i, p)| {
                        (i % wide).abs_diff(wide / 2) > 280 * scale && [p.r, p.g, p.b] == quiet
                    })
                    .count()
                };
                let (before, after) = (count(&plain), count(&shot));
                assert!(before > 40, "{name}: no icons, {before}");
                assert!(after <= 16, "{name}: {after} of {before} are left");
            }
        }
    }
}
