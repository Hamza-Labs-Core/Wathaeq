// SPDX-License-Identifier: MPL-2.0
mod common;

use common::{find, on_ui_thread, pages, press_button, settle, window};
use slint::ComponentHandle;
use wathaeq_slint::palette_commands;

#[test]
fn read_only_command_and_accessible_playback_controls() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let name = if rtl {
                "القراءة بصوت عالٍ"
            } else {
                "Read aloud"
            };
            assert!(palette_commands(name, false, false)
                .iter()
                .any(|row| row.en == "Read aloud"));
            let (ui, _) = window(pages(&["First", "Second"]), "Read.pdf", rtl);
            ui.set_dark(rtl);
            ui.invoke_run_command("speech-play".into());
            assert!(ui.get_speaking());
            // Pause before the first timer tick. CI needs neither audio nor installed voices.
            ui.invoke_speech("play".into());
            assert!(ui.get_speech_paused());
            settle(ui.window());
            let labels = if rtl {
                ["السابق", "متابعة", "التالي", "أبطأ", "أسرع", "إيقاف"]
            } else {
                ["Previous", "Continue", "Next", "Slower", "Faster", "Stop"]
            };
            for label in labels {
                assert!(find(ui.window(), label).is_some(), "{label}");
            }
            ui.invoke_speech("play".into());
            assert!(!ui.get_speech_paused());
            ui.invoke_speech("play".into());
            press_button(ui.window(), labels[5]);
            assert!(!ui.get_speaking());
            assert!(!ui.get_speech_paused());
        }
    });
}
