// SPDX-License-Identifier: MPL-2.0
//! Exercise the same window callbacks, keyboard focus and page hits as a reader.
mod common;
use common::{hold, key, let_go, move_to, on_ui_thread, pages, settle, window};
use slint::{
    platform::{Key, WindowEvent},
    ComponentHandle, Model, SharedString,
};
use wathaeq_core::MarkKind;
use wathaeq_slint::{Markup, PageTools, PageView, Session, ViewerWindow};

fn shifted(ui: &ViewerWindow, arrow: Key) {
    let shift: SharedString = Key::Shift.into();
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: shift.clone(),
    });
    key(ui.window(), arrow);
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: shift });
}

#[test]
fn zoom_marquee_and_lens_use_the_page_keys_in_both_languages() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, _) = window(pages(&["Small print"]), "Plan.pdf", rtl);
            ui.set_zoom(1.);
            let tools = ui.global::<PageTools>();
            let paper = ui.global::<PageView>();
            paper.set_choice(1);
            paper.set_force(false);
            let colors = || (ui.get_invert_paper(), ui.get_paper_mode());

            // Night paper inverts the light theme. The dark theme uses the selected
            // PageView palette instead, independently of the interface language.
            for (dark, invert) in [(false, false), (false, true), (true, false)] {
                ui.set_dark(dark);
                ui.set_invert_paper(invert);
                settle(ui.window());
                let expected = (invert, i32::from(dark));
                assert_eq!(colors(), expected);
                ui.invoke_run_command("magnifier".into());
                settle(ui.window());
                assert_eq!(tools.get_mode(), 2);
                let start = tools.get_pos_x();
                key(ui.window(), Key::RightArrow);
                assert!(tools.get_pos_x() > start);
                let at = common::line_at(&ui, "Small print");
                move_to(&ui, at);
                assert!(tools.get_pos_x() < 160.);
                assert_eq!(colors(), expected);
                key(ui.window(), Key::Escape);
                assert_eq!(tools.get_mode(), 0);
            }
            ui.invoke_run_command("zoom-area".into());
            let at = common::line_at(&ui, "Small print");
            let width = tools.get_box_w();
            move_to(&ui, (at.0 + 24., at.1 + 12.));
            assert_eq!(tools.get_box_w(), width);
            shifted(&ui, Key::RightArrow);
            assert!(tools.get_box_w() > width);
            key(ui.window(), Key::Return);
            settle(ui.window());
            assert!(ui.get_zoom() > 1. && ui.get_zoom() <= 8.);
            assert_eq!(tools.get_mode(), 0);
            assert!(!ui.get_dirty());
            let _ = ui.hide();
        }
    });
}

#[test]
fn reverse_drag_fits_the_box_and_preserves_the_page() {
    on_ui_thread(|| {
        let (ui, _) = window(pages(&["Small print"]), "Plan.pdf", false);
        ui.set_zoom(1.);
        ui.invoke_run_command("zoom-area".into());
        let (x, y) = common::line_at(&ui, "Small print");
        hold(&ui, (x + 120., y + 80.));
        move_to(&ui, (x, y));
        let_go(&ui, (x, y));
        settle(ui.window());
        assert_eq!(ui.global::<PageTools>().get_mode(), 0);
        assert!(ui.get_zoom() > 1.);
        assert_eq!(ui.get_current_page(), 1);
        let _ = ui.hide();
    });
}

#[test]
fn keyboard_measurement_respects_the_grid_rotation_and_arabic_ratio() {
    on_ui_thread(|| {
        let (ui, saved) = window(
            common::cropped(&["Drawing"], "/UserUnit 2", ""),
            "Plan.pdf",
            true,
        );
        ui.set_rotation(90);
        ui.set_zoom(1.);
        settle(ui.window());
        ui.invoke_run_command("measure".into());
        settle(ui.window());
        let tools = ui.global::<PageTools>();
        tools.set_ratio_text("١:١٢".into());
        tools.set_units(3);
        tools.set_grid(true);
        tools.set_guides(true);
        assert!((tools.get_factor() - 1. / 3.).abs() < 0.001);
        let spacing = tools.get_step() / 4.;
        tools.invoke_aim(spacing * 0.9, spacing * 1.2, 300., 400.);
        assert!((tools.get_pos_x() - spacing).abs() < 0.01);
        key(ui.window(), " ");
        assert_eq!(tools.get_count(), 1);
        key(ui.window(), Key::RightArrow);
        key(ui.window(), Key::Return);
        settle(ui.window());
        let cards = ui.global::<Markup>().get_cards();
        assert_eq!(cards.row_count(), 1);
        let card = cards.row_data(0).unwrap();
        assert_eq!(card.kind, 18);
        assert!(card.text.contains("بوصة"));
        ui.invoke_organize_undo();
        assert_eq!(cards.row_count(), 0);
        ui.invoke_organize_redo();
        assert_eq!(cards.row_count(), 1);
        tools.set_mode(5);
        key(ui.window(), " ");
        key(ui.window(), Key::DownArrow);
        key(ui.window(), " ");
        key(ui.window(), Key::LeftArrow);
        key(ui.window(), " ");
        key(ui.window(), Key::Backspace);
        assert_eq!(tools.get_count(), 2);
        key(ui.window(), " ");
        key(ui.window(), Key::Return);
        assert_eq!(cards.row_count(), 2);
        ui.invoke_organize_save(false, false);
        let mut file = Session::open(saved.borrow().last().unwrap().clone()).unwrap();
        assert_eq!(file.comments()[0].kind, MarkKind::Distance);
        assert_eq!(file.comments()[1].kind, MarkKind::Area);
        assert!(file.comments()[1].text.contains('²'));
        let _ = ui.hide();
    });
}

#[test]
fn proofreading_with_a_selection_and_a_point_keeps_only_one_replacement_card() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, saved) = window(pages(&["Proofread this"]), "Proof.pdf", rtl);
            let marks = ui.global::<Markup>();
            ui.invoke_focus_viewer();
            for _ in 0..4 {
                shifted(&ui, if rtl { Key::LeftArrow } else { Key::RightArrow });
            }
            ui.invoke_run_command("squiggly".into());
            assert_eq!(marks.get_cards().row_data(0).unwrap().kind, 17);
            ui.invoke_select_all(0);
            ui.invoke_run_command("replace-text".into());
            settle(ui.window());
            assert_eq!(marks.get_cards().row_data(1).unwrap().kind, 16);
            assert!(ui.get_inline_editor_focused());
            marks.set_draft("بديل".into());
            marks.invoke_commit();
            ui.invoke_focus_viewer();
            ui.invoke_run_command("insert-text".into());
            let at = common::line_at(&ui, "Proofread this");
            common::tap(ui.window(), at);
            settle(ui.window());
            assert_eq!(marks.get_cards().row_data(2).unwrap().kind, 15);
            marks.set_draft("also".into());
            marks.invoke_commit();
            ui.invoke_organize_save(false, false);
            let mut file = Session::open(saved.borrow().last().unwrap().clone()).unwrap();
            let comments = file.comments();
            assert_eq!(comments.len(), 3);
            assert_eq!(comments[1].text, "بديل");
            assert_eq!(comments[2].text, "also");
            let _ = ui.hide();
        }
    });
}

#[test]
fn moving_a_guide_keeps_the_document_clean_until_a_measurement_is_made() {
    on_ui_thread(|| {
        let (ui, _) = window(pages(&["Drawing"]), "Plan.pdf", false);
        ui.set_zoom(1.);
        ui.invoke_run_command("measure".into());
        let tools = ui.global::<PageTools>();
        tools.set_guides(true);
        tools.set_rulers(false);
        let (x, y) = common::line_at(&ui, "Drawing");
        move_to(&ui, (x, y));
        let start = tools.get_pos_x();
        move_to(&ui, (x + 12., y));
        assert!((tools.get_pos_x() - start - 12.).abs() < 1.);
        assert_eq!(tools.get_count(), 0);
        tools.set_guide_x(start);
        tools.set_guide_y(240.);
        settle(ui.window());
        hold(&ui, (x, y));
        move_to(&ui, (x + 24., y));
        assert!((tools.get_guide_x() - start - 24.).abs() < 1.);
        let_go(&ui, (x + 24., y));
        assert!((tools.get_guide_x() - start - 24.).abs() < 1.);
        tools.invoke_move_by(1., 0., false, true, 400., 300.);
        assert!(tools.get_guide_x() > start + 24.);
        assert_eq!(tools.get_count(), 0);
        assert!(!ui.get_dirty());
        tools.set_guides(false);
        hold(&ui, (x, y));
        move_to(&ui, (x + 72., y + 12.));
        let_go(&ui, (x + 72., y + 12.));
        settle(ui.window());
        assert_eq!(ui.global::<Markup>().get_cards().row_count(), 1);
        assert!(ui.get_dirty());
        let _ = ui.hide();
    });
}
