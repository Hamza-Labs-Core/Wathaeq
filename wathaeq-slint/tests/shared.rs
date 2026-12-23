// SPDX-License-Identifier: MPL-2.0
//! Pictures of Settings, help and the question before help opens the website, made on CI.
mod common;

use common::{on_ui_thread, picture, pump, settle};
use maktab_kit::settings;
use maktab_kit::shared::{Choices, Language, Theme};
use slint::{platform::WindowEvent, ComponentHandle, LogicalSize};
use std::path::{Path, PathBuf};
use wathaeq_slint::{start_settings, HelpWindow, MaktabHelp, MaktabSettings, SettingsWindow};

/// The window as it looks at 2x.
fn draw<T: ComponentHandle>(ui: &T, (width, height): (f32, f32), file: &Path) {
    let size = LogicalSize::new(width, height);
    let scale_factor = 2.;
    ui.window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
    ui.window().set_size(size.to_physical(scale_factor));
    ui.window().dispatch_event(WindowEvent::Resized { size });
    for _ in 0..3 {
        ui.window().take_snapshot().unwrap();
        pump();
    }
    let shot = ui.window().take_snapshot().unwrap();
    let png = wathaeq_core::encode_png(shot.width(), shot.height(), shot.as_bytes()).unwrap();
    std::fs::write(file, png).unwrap();
}

/// `retina-{ar,en}-{settings,help,help-online}-{dark,light}.png`.
#[test]
#[ignore = "writes pictures to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    // Wathaeq has one window, and help asks in it. So each language is a run of its own.
    let Ok(only) = std::env::var("WATHAEQ_SHOTS_LANG") else {
        for lang in ["ar", "en"] {
            let run = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact", "screenshots"])
                .env("WATHAEQ_SHOTS_LANG", lang)
                .status();
            assert!(run.unwrap().success(), "the pictures in {lang}");
        }
        return;
    };
    on_ui_thread(move || {
        start_settings(None);
        for (lang, language) in [("ar", Language::Arabic), ("en", Language::English)] {
            if lang != only {
                continue;
            }
            let sample = format!("../docs/samples/agreement-{lang}.pdf");
            let sample = Path::new(env!("CARGO_MANIFEST_DIR")).join(sample);
            let sample = std::fs::read(sample).unwrap();
            let (ui, _) = common::window(sample, "agreement.pdf", lang == "ar");
            for (name, theme) in [("dark", Theme::Dark), ("light", Theme::Light)] {
                settings::change(Choices {
                    language: Some(language),
                    theme: Some(theme),
                    ..Choices::default()
                });
                settle(ui.window());
                let file = |what: &str| dir.join(format!("retina-{lang}-{what}-{name}.png"));
                ui.global::<MaktabSettings>().invoke_open();
                let window = settings::window::<SettingsWindow>().unwrap();
                draw(&window, (560., 620.), &file("settings"));
                window.hide().unwrap();
                ui.global::<MaktabHelp>()
                    .invoke_open("settings-and-themes".into());
                let window = settings::window::<HelpWindow>().unwrap();
                draw(&window, (940., 640.), &file("help"));
                window.global::<MaktabHelp>().invoke_online();
                window.hide().unwrap();
                assert!(!ui.get_pending_link_url().is_empty(), "the question shows");
                picture(&ui, &file("help-online"));
                ui.set_pending_link_url("".into());
            }
            let _ = ui.hide();
        }
    });
}
