// SPDX-License-Identifier: MPL-2.0
//! The private, single-exchange process never initializes the viewer.
use std::process::ExitCode;
use wathaeq_core::hub::Mode;

pub(super) fn run(mode: Mode) -> ExitCode {
    if !wathaeq_slint::hub_parent::authenticated() {
        return ExitCode::FAILURE;
    }
    let Some(folder) = wathaeq_slint::data_folder() else {
        return ExitCode::FAILURE;
    };
    wathaeq_core::hub::run(
        mode,
        &folder,
        std::io::stdin().lock(),
        std::io::stdout().lock(),
    )
}
