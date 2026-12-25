// SPDX-License-Identifier: MPL-2.0
//! What the title bar draws on its cloth when it is used: borders under the
//! pointer, focus rings, the frame of the name and the page
//! button.
//! These parts are Wathaeq's own and not the Kit's. Alone in its file, for the renderer.
mod host {
    #![allow(clippy::all, dead_code, unused_imports)]
    include!(concat!(env!("OUT_DIR"), "/bar_host.rs"));
}
use host::{BarHost, PageView, Tokens};
use i_slint_backend_testing::{ElementHandle, TestingBackend, TestingBackendOptions};
use maktab_kit::graphic::inks;
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{
    ComponentHandle, LogicalPosition, LogicalSize, Rgba8Pixel, SharedPixelBuffer, SharedString,
};
use std::time::Duration;

/// The bar's own buttons that any window has.
const BUTTONS: [&str; 3] = [
    "TitleBar::switcher",
    "TitleBar::max-button",
    "TitleBar::close",
];
const FIELD: &str = "TitleBar::field";
const NAME: &str = "TitleBar::title";

fn element(ui: &BarHost, id: &str) -> ElementHandle {
    ElementHandle::find_by_element_id(ui, id)
        .find(|e| e.size().width > 0.)
        .unwrap_or_else(|| panic!("no {id}"))
}

fn middle(e: &ElementHandle) -> LogicalPosition {
    let (at, size) = (e.absolute_position(), e.size());
    LogicalPosition::new(at.x + size.width / 2., at.y + size.height / 2.)
}

fn drawn(ui: &BarHost) -> SharedPixelBuffer<Rgba8Pixel> {
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
    ui.window().take_snapshot().unwrap()
}

/// The first four rows of the element, in its middle: at 2x a border has two
/// of them and a focus ring four.
fn edge(ui: &BarHost, id: &str) -> [[u8; 3]; 4] {
    let shot = drawn(ui);
    let e = element(ui, id);
    let x = (middle(&e).x * 2.) as usize;
    let y = (e.absolute_position().y * 2.).round() as usize;
    std::array::from_fn(|row| {
        let p = shot.as_slice()[(y + row) * shot.width() as usize + x];
        [p.r, p.g, p.b]
    })
}

fn point(ui: &BarHost, position: LogicalPosition) {
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
}

fn press(ui: &BarHost, key: Key) {
    let text: SharedString = key.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

#[test]
fn what_is_used_is_drawn_in_the_ink_of_the_cloth() {
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: true,
        threading: false,
        renderer_name: Some("software".into()),
    })))
    .unwrap();
    for (rtl, dark) in [(false, false), (false, true), (true, false), (true, true)] {
        let case = format!("rtl {rtl}, dark {dark}");
        // A window for each, so that no focus is left from the last one.
        let ui = BarHost::new().unwrap();
        ui.global::<Tokens>().set_rtl(rtl);
        ui.global::<Tokens>().set_dark(dark);
        ui.show().unwrap();
        let window = ui.window();
        let size = LogicalSize::new(1440., 40.);
        window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 2. });
        window.set_size(size.to_physical(2.));
        window.dispatch_event(WindowEvent::Resized { size });
        window.dispatch_event(WindowEvent::WindowActiveChanged(true));
        let (ink, border) = (inks(dark).ink, inks(dark).border);

        // Under the pointer.
        for id in BUTTONS {
            let rest = edge(&ui, id);
            assert!(!rest.contains(&ink), "{id} at rest, {case}: {rest:?}");
            point(&ui, middle(&element(&ui, id)));
            let hover = edge(&ui, id);
            if id == "TitleBar::close" {
                let [r, g, b] = hover[0];
                assert!(r > 200 && g < 130 && b < 130, "{id}, {case}: {hover:?}");
            } else {
                assert_eq!(hover[..2], [ink; 2], "the border of {id}, {case}");
                assert_ne!(hover[2], ink, "{id} has a border and no ring, {case}");
            }
            window.dispatch_event(WindowEvent::PointerExited);
            assert_eq!(edge(&ui, id), rest, "{id} after the pointer, {case}");
        }
        assert_eq!(edge(&ui, FIELD)[..2], [border; 2], "the field, {case}");
        point(&ui, middle(&element(&ui, FIELD)));
        assert_eq!(edge(&ui, FIELD)[..2], [ink; 2], "the field, {case}");
        window.dispatch_event(WindowEvent::PointerExited);

        // The name: a frame under the pointer, and while it is changed.
        let rest = edge(&ui, NAME);
        assert!(!rest.contains(&border), "the name at rest, {case}");
        let position = middle(&element(&ui, NAME));
        point(&ui, position);
        assert_eq!(edge(&ui, NAME)[..2], [border; 2], "the name, {case}");
        let button = PointerEventButton::Left;
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
        window.dispatch_event(WindowEvent::PointerExited);
        assert_eq!(edge(&ui, NAME)[..2], [border; 2], "renaming, {case}");
        press(&ui, Key::Escape);
        assert_eq!(edge(&ui, NAME), rest, "the name again, {case}");

        // Tab brings the ring to each of them once.
        let mut ringed = [false; 4];
        for _ in 0..24 {
            press(&ui, Key::Tab);
            for (id, ringed) in BUTTONS.iter().chain([&FIELD]).zip(&mut ringed) {
                *ringed |= edge(&ui, id) == [ink; 4];
            }
        }
        assert_eq!(
            ringed, [true; 4],
            "rings on {BUTTONS:?} and the field, {case}"
        );

        // The page button keeps a solid plate while a dark page is chosen.
        if dark {
            let plate = |ui: &BarHost| {
                let shot = drawn(ui);
                let menu = ElementHandle::find_by_element_type_name(ui, "PaperMenu")
                    .find(|e| e.size().width > 0.)
                    .expect("the page button");
                // Between its two halves.
                let at = middle(&menu);
                let (x, y) = ((at.x * 2.) as usize, (at.y * 2.) as usize);
                let p = shot.as_slice()[y * shot.width() as usize + x];
                [p.r, p.g, p.b]
            };
            let surface = ui.global::<Tokens>().get_surface();
            let surface = [surface.red(), surface.green(), surface.blue()];
            assert_ne!(plate(&ui), surface, "nothing is chosen, {case}");
            ui.global::<PageView>().set_choice(1);
            assert_eq!(plate(&ui), surface, "a dark page is chosen, {case}");
        }
        ui.hide().unwrap();
    }
}
