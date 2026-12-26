// SPDX-License-Identifier: MPL-2.0
//! The computer shuts down while a file is open. With unsaved work the window asks and stays, with
//! none it holds nothing up. Real windows on Windows and macOS, with the messages of the system.
mod system;

use maktab_kit::settings;
use maktab_kit::shared::{Choices, Language};
use maktab_kit::update::{StagedUpdate, TransferError, UpdateConfig};
use slint::ComponentHandle;
use std::path::{Path, PathBuf};
use std::sync::{atomic::AtomicBool, Arc};
use system::{end, has_copy, later, log};
use wathaeq_core::Limits;
use wathaeq_slint::{
    leaving::hear_the_end,
    update::{parse_release_public_key, UpdateBackend, RELEASE_PUB_HEX},
    window_with_tabs_and_update_backend, CloseAnswer, CloseQuestion, ExportTarget, PrintState,
    ViewerWindow,
};

struct NoUpdates;
impl UpdateBackend for NoUpdates {
    fn check_and_stage(
        &self,
        _: &UpdateConfig,
        _: &AtomicBool,
        _: &AtomicBool,
    ) -> Result<Option<StagedUpdate>, TransferError> {
        Ok(None)
    }
}

fn copies(folder: &Path) -> PathBuf {
    folder.join("unsaved")
}

/// Each window keeps its copies in a folder of its own.
fn is_kept(copies: &Path) -> bool {
    let mut windows = std::fs::read_dir(copies).into_iter().flatten().flatten();
    windows.any(|own| has_copy(&own.path(), "unsaved"))
}

fn child(case: &str, folder: &Path) {
    // No display there. The signal needs none.
    #[cfg(target_os = "linux")]
    i_slint_backend_testing::init_integration_test_with_system_time();
    // In English, whatever the system speaks, and kept nowhere. The reason on
    // the screen of the system is in the language of these settings.
    settings::start_in(
        None,
        Choices {
            language: Some(Language::English),
            ..Choices::default()
        },
    );
    let updates = UpdateConfig::with_dirs(
        "Wathaeq",
        "وثائق",
        "0.1.6",
        "https://example.invalid/release.json",
        parse_release_public_key(RELEASE_PUB_HEX).unwrap(),
        folder.join("install"),
        folder.join("staging"),
    );
    let (ui, tabs) = window_with_tabs_and_update_backend(
        false,
        Limits::standalone(),
        |_, _| {
            (
                |_: Vec<u8>, _: bool, _: &[PathBuf]| Ok("Saved".to_string()),
                |_, _: &ExportTarget| Ok(String::new()),
            )
        },
        |_| {},
        updates,
        false,
        Arc::new(NoUpdates),
    )
    .unwrap();
    let file = folder.join("agreement.pdf");
    let sample = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../docs/samples/agreement-en.pdf"
    );
    std::fs::copy(sample, &file).unwrap();
    tabs.open(file);
    // As the app does it.
    let copies = copies(folder);
    tabs.keep_unsaved(&copies);
    hear_the_end(&ui, &tabs);
    ui.show().unwrap();

    let (weak, case) = (ui.as_weak(), case.to_owned());
    later(3000, move || {
        let ui = weak.unwrap();
        assert!(ui.get_pages() > 0 && !ui.get_dirty());
        let changes = matches!(case.as_str(), "changed" | "arabic" | "kept");
        match case.as_str() {
            _ if changes => ui.invoke_organize_insert_blank(),
            // A watermark that is not applied.
            "typed" => ui.set_watermark_text("Draft 7".into()),
            // On its way to the printer, for as long as this program runs.
            "job" => {
                ui.global::<PrintState>().set_open(true);
                ui.global::<PrintState>().set_printing(true);
            }
            _ => {}
        }
        assert_eq!(ui.get_dirty(), changes);
        // Chosen while the window is open: the reason has to follow.
        if case == "arabic" {
            settings::toggle_language();
        }
        assert_eq!(ui.get_rtl(), case == "arabic", "the language");
        log("ready");
        let weak = ui.as_weak();
        let keeps = case == "kept";
        later(2500, move || {
            see(&weak.unwrap(), changes.then_some(&*copies), keeps);
        });
        let reason = match case.as_str() {
            "job" => "being printed",
            "arabic" => "تغييرات غير محفوظة",
            _ => "unsaved changes",
        };
        end(ui.window(), reason);
    });
    slint::run_event_loop().unwrap();
    log("left");
    drop(tabs);
}

/// What is on screen some time later, for a program that is still there.
fn see(ui: &ViewerWindow, copies: Option<&Path>, keeps: bool) {
    assert!(ui.window().is_visible());
    let question = ui.global::<CloseQuestion>();
    if question.get_open() {
        assert!(copies.is_none_or(is_kept), "no recovery copy");
        log("asks");
        if keeps {
            return keep_editing(ui);
        }
        // Closed by the answer, the last window ends the loop.
        return question.invoke_answer(CloseAnswer::Discard);
    }
    log(if ui.global::<PrintState>().get_asking() {
        "asks about the print job"
    } else {
        "goes on"
    });
    slint::quit_event_loop().unwrap();
}

/// The other answer. The session goes on, and so does the work, and the next
/// shutdown asks again.
fn keep_editing(ui: &ViewerWindow) {
    ui.global::<CloseQuestion>()
        .invoke_answer(CloseAnswer::Cancel);
    let weak = ui.as_weak();
    later(1500, move || {
        let ui = weak.unwrap();
        assert!(ui.window().is_visible() && ui.get_dirty());
        assert!(!ui.global::<CloseQuestion>().get_open());
        log("goes on");
        let weak = ui.as_weak();
        later(2500, move || see(&weak.unwrap(), None, false));
        end(ui.window(), "unsaved changes");
    });
}

fn main() {
    if let Some((case, folder)) = system::case() {
        return child(&case, &folder);
    }
    let cases: &[(&str, &[&str])] = if cfg!(windows) {
        &[
            ("clean", &["ready", "may end", "goes on", "left"]),
            ("changed", &["ready", "not yet", "asks", "left"]),
            ("arabic", &["ready", "not yet", "asks", "left"]),
            (
                "kept",
                &[
                    "ready", "not yet", "asks", "goes on", "not yet", "asks", "left",
                ],
            ),
            ("typed", &["ready", "not yet", "asks", "left"]),
            (
                "job",
                &["ready", "not yet", "asks about the print job", "left"],
            ),
        ]
    } else if cfg!(target_os = "macos") {
        // Without a question the system ends the program at once.
        &[
            ("clean", &["ready"]),
            ("changed", &["ready", "asks", "left"]),
            ("kept", &["ready", "asks", "goes on", "asks", "left"]),
            ("typed", &["ready", "asks", "left"]),
            ("job", &["ready", "asks about the print job", "left"]),
        ]
    } else {
        &[("clean", &["ready"]), ("changed", &["ready"])]
    };
    system::check(cases, |case, folder| {
        // On Linux the copy is all there is.
        if cfg!(target_os = "linux") {
            assert_eq!(is_kept(&copies(folder)), case == "changed", "{case}");
        }
    });
}
