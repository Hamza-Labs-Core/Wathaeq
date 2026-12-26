// SPDX-License-Identifier: MPL-2.0
//! What the system hears when it wants to end the app: at a shutdown, when the user signs out, for
//! an installer, and with Quit from the Dock.
use crate::{is_closing, TabSet, ViewerWindow};
use maktab_kit::session::{self, Unsaved};
use std::rc::Rc;

/// None of these close the window the usual way. With unsaved work in one of its tabs it asks as
/// its close button does, and the session waits for the answer.
pub fn hear_the_end(win: &ViewerWindow, tabs: &Rc<TabSet>) {
    let (keeps, holds) = (Rc::downgrade(tabs), Rc::downgrade(tabs));
    session::install(
        win,
        move |_, left| {
            keeps
                .upgrade()
                .is_none_or(|tabs| tabs.keep_for_shutdown(left))
        },
        move |_| {
            holds.upgrade().map_or(Unsaved::NOTHING, |tabs| {
                let (changes, running) = tabs.would_lose();
                Unsaved::of(changes, running)
            })
        },
        is_closing,
    );
}
