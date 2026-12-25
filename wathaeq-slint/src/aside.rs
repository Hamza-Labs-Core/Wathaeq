// SPDX-License-Identifier: MPL-2.0
//! What was typed, ticked or drawn for a file and is not in it yet, while another tab shows. It
//! can be a password: it stays in memory, is in no recovery copy, and is never written to a log.

use super::{Protecting, Session, Signing, Splitting, ViewerWindow};
use slint::{ComponentHandle, SharedString};
use std::cell::RefCell;
use std::sync::Arc;
use wathaeq_core::SignPicture;

/// Has no `Debug`, so that nothing prints it.
#[derive(Default)]
pub(crate) struct Aside {
    secret: Option<Secret>,
    pub(crate) pages: Pages,
    pub(crate) signature: Option<Signature>,
    /// The last job that makes files out of this document.
    pub(crate) job: i32,
}

struct Secret {
    password: SharedString,
    again: SharedString,
    owner: SharedString,
    owner_again: SharedString,
    print: bool,
    copy: bool,
    change: bool,
    comment: bool,
}

/// Page numbers, and the ones that files were made of, or are made of now.
#[derive(Default)]
pub(crate) struct Pages {
    pages: SharedString,
    lists: SharedString,
    applied_pages: SharedString,
    applied_lists: SharedString,
    making_pages: SharedString,
    making_lists: SharedString,
    way: i32,
}

/// What the signature panel shows.
pub(crate) struct Signature {
    pub(crate) strokes: Vec<Vec<(f32, f32)>>,
    pub(crate) typed: SharedString,
    pub(crate) picture: Option<Arc<SignPicture>>,
    pub(crate) mode: i32,
    pub(crate) ink: i32,
    pub(crate) keep: bool,
}

impl Pages {
    /// As the window has them.
    pub(crate) fn of(win: &ViewerWindow) -> Self {
        let ui = win.global::<Splitting>();
        Self {
            pages: ui.get_pages(),
            lists: ui.get_lists(),
            applied_pages: ui.get_applied_pages(),
            applied_lists: ui.get_applied_lists(),
            making_pages: ui.get_making_pages(),
            making_lists: ui.get_making_lists(),
            way: ui.get_way(),
        }
    }

    pub(crate) fn show(self, win: &ViewerWindow) {
        let ui = win.global::<Splitting>();
        if self.lists_wait() {
            // The field shows only with this way of splitting.
            ui.set_way(self.way);
        }
        ui.set_pages(self.pages);
        ui.set_lists(self.lists);
        ui.set_applied_pages(self.applied_pages);
        ui.set_applied_lists(self.applied_lists);
        ui.set_making_pages(self.making_pages);
        ui.set_making_lists(self.making_lists);
    }

    /// The job is over. Without its files the numbers wait again.
    pub(crate) fn end(&mut self, made: bool) {
        let pages = std::mem::take(&mut self.making_pages);
        let lists = std::mem::take(&mut self.making_lists);
        if made && !pages.is_empty() {
            self.applied_pages = pages;
        }
        if made && !lists.is_empty() {
            self.applied_lists = lists;
        }
    }

    /// The same as `Splitting.waits`.
    fn waits(&self) -> bool {
        let pages = &self.pages;
        self.lists_wait()
            || !(pages.is_empty() || *pages == self.applied_pages || *pages == self.making_pages)
    }

    fn lists_wait(&self) -> bool {
        let lists = &self.lists;
        !(lists.is_empty() || *lists == self.applied_lists || *lists == self.making_lists)
    }
}

impl Aside {
    /// Whether closing the file would lose something here. Nothing is here while its tab shows.
    pub(crate) fn waits(&self) -> bool {
        self.secret.is_some() || self.signature.is_some() || self.pages.waits()
    }
}

/// Keep what waits in the panels with its file, before another one shows.
pub(crate) fn set_aside(win: &ViewerWindow, state: &RefCell<Session>) {
    let ui = win.global::<Protecting>();
    let secret = ui.get_waits().then(|| Secret {
        password: ui.get_password(),
        again: ui.get_password_again(),
        owner: ui.get_owner(),
        owner_again: ui.get_owner_again(),
        print: ui.get_print(),
        copy: ui.get_copy(),
        change: ui.get_change(),
        comment: ui.get_comment(),
    });
    {
        let aside = &mut state.borrow_mut().aside;
        aside.secret = secret;
        aside.pages = Pages::of(win);
    }
    win.global::<Signing>().invoke_set_aside();
}

/// Put it back in the panels, once the window belongs to the file again.
pub(crate) fn bring_back(win: &ViewerWindow, state: &RefCell<Session>) {
    let pages = std::mem::take(&mut state.borrow_mut().aside.pages);
    pages.show(win);
    if state.borrow().aside.secret.is_some() {
        let ui = win.global::<Protecting>();
        ui.invoke_start();
        // It stays aside, and is still asked about, if the panel does not open.
        let secret = state.borrow_mut().aside.secret.take_if(|_| ui.get_open());
        if let Some(secret) = secret {
            ui.set_password(secret.password);
            ui.set_password_again(secret.again);
            ui.set_owner(secret.owner);
            ui.set_owner_again(secret.owner_again);
            ui.set_print(secret.print);
            ui.set_copy(secret.copy);
            ui.set_change(secret.change);
            ui.set_comment(secret.comment);
        }
    }
    win.global::<Signing>().invoke_bring_back();
}
