// SPDX-License-Identifier: MPL-2.0
//! The panel that gives saved files a password. What was typed leaves the window as soon as the
//! panel closes; the session keeps only the keys that go into the file.

use super::{sync_organizer_ui, Markup, Protecting, Session, Signing, ViewerWindow};
use slint::ComponentHandle;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use wathaeq_core::{may_be_refused, Allowed, PasswordProblem, Protection};

const NOT_ALLOWED: (&str, &str) = (
    "The author of this file limits what may be done with it, so its passwords can't be changed here.",
    "وضع صاحب هذا الملف قيودًا على استخدامه، لذلك لا يمكن تغيير كلمات مروره هنا.",
);

fn say(texts: (&str, &str), rtl: bool) -> slint::SharedString {
    if rtl { texts.1 } else { texts.0 }.into()
}

fn problem(what: PasswordProblem) -> (&'static str, &'static str) {
    match what {
        PasswordProblem::Missing => ("Type a password.", "اكتب كلمة مرور."),
        PasswordProblem::LimitsNeedOwner => (
            "Type the password that lifts the limits.",
            "اكتب كلمة المرور التي ترفع القيود.",
        ),
        PasswordProblem::Same => (
            "The two passwords must differ, or everyone who opens the file can lift the limits.",
            "يجب أن تختلف كلمتا المرور، وإلا استطاع كل من يفتح الملف رفع القيود.",
        ),
        PasswordProblem::TooLong => (
            "This password is too long for a PDF.",
            "كلمة المرور هذه أطول مما يقبله ملف PDF.",
        ),
        PasswordProblem::BadCharacter => (
            "This password has a character that can't be seen or typed. Type it instead of pasting it.",
            "في كلمة المرور هذه رمز لا يُرى ولا يُكتب. اكتبها بدل لصقها.",
        ),
        PasswordProblem::NoRandom => (
            "This computer gave no random numbers, so the file can't be locked.",
            "لم يوفر هذا الجهاز أرقامًا عشوائية، لذلك لا يمكن قفل الملف.",
        ),
    }
}

/// Forget what was typed.
fn clear(ui: &Protecting<'_>) {
    ui.set_password("".into());
    ui.set_password_again("".into());
    ui.set_owner("".into());
    ui.set_owner_again("".into());
    ui.set_problem("".into());
}

fn show(ui: &Protecting<'_>, session: &Session) {
    let now = session.edit_session().protection();
    let allowed = now.map(Protection::allowed).unwrap_or_default();
    ui.set_on(now.is_some());
    ui.set_print(allowed.print);
    ui.set_copy(allowed.copy);
    ui.set_change(allowed.change);
    ui.set_comment(allowed.comment);
    ui.set_ticked_before(ui.get_ticked());
}

/// The passwords in the panel, or what is wrong with them. `open_copy` says that the person agreed
/// to a copy of a locked file that everyone can open.
fn read(
    ui: &Protecting<'_>,
    session: &Session,
    open_copy: bool,
) -> Result<Protection, (&'static str, &'static str)> {
    let limits = ui.get_limits();
    if ui.get_password() != ui.get_password_again()
        || (limits && ui.get_owner() != ui.get_owner_again())
    {
        return Err((
            "The password and its repeat differ.",
            "كلمة المرور وتكرارها مختلفان.",
        ));
    }
    // Limits alone would let everyone open what needs a password so far.
    if limits && ui.get_password().is_empty() {
        let edit = session.edit_session();
        if edit.protection().is_some_and(Protection::asks_to_open) {
            return Err((
                "Type the password for opening again, or remove the password first.",
                "اكتب كلمة المرور لفتح الملف مرة أخرى، أو أزل كلمة المرور أولًا.",
            ));
        }
        if edit.requires_decrypt_consent() && !open_copy {
            return Err((
                "The file you opened has a password. Type one to open the new file too.",
                "للملف الذي فتحته كلمة مرور. اكتب كلمة مرور لفتح الملف الجديد أيضًا.",
            ));
        }
    }
    // Typed before the limits were taken away again.
    let owner = if limits {
        ui.get_owner()
    } else {
        slint::SharedString::default()
    };
    let allowed = Allowed {
        print: ui.get_print(),
        copy: ui.get_copy(),
        change: ui.get_change(),
        comment: ui.get_comment(),
    };
    Protection::new(&ui.get_password(), &owner, allowed).map_err(problem)
}

/// Wire the panel of `win` to its session.
pub(crate) fn bind(
    win: &ViewerWindow,
    state: &Rc<RefCell<Session>>,
    installing: &Arc<AtomicBool>,
    can_save: bool,
) {
    let ui = win.global::<Protecting>();
    clear(&ui);
    ui.set_open(false);
    ui.set_available(can_save);
    show(&ui, &state.borrow());
    ui.on_may_be_refused(|word| may_be_refused(&word));

    let weak = win.as_weak();
    let session = Rc::clone(state);
    ui.on_start(move || {
        let Some(win) = weak.upgrade() else { return };
        let ui = win.global::<Protecting>();
        if !can_save || win.get_pages() == 0 || ui.get_open() {
            return;
        }
        let s = session.borrow();
        if !s.edit_session().can_protect() {
            win.set_error_text(say(NOT_ALLOWED, win.get_rtl()));
            return;
        }
        win.global::<Signing>().set_open(false);
        clear(&ui);
        show(&ui, &s);
        ui.set_open(true);
    });
    let weak = win.as_weak();
    ui.on_close(move || {
        if let Some(win) = weak.upgrade() {
            let ui = win.global::<Protecting>();
            clear(&ui);
            ui.set_open(false);
        }
    });
    let weak = win.as_weak();
    let session = Rc::clone(state);
    let busy = Arc::clone(installing);
    ui.on_apply(move || {
        let Some(win) = weak.upgrade() else { return };
        // A question that is open must be answered first.
        if busy.load(Ordering::SeqCst) || !win.global::<Markup>().get_question().is_empty() {
            return;
        }
        let rtl = win.get_rtl();
        let ui = win.global::<Protecting>();
        let open_copy = win.get_allow_decrypt_save();
        let protection = read(&ui, &session.borrow(), open_copy);
        let protection = match protection {
            Ok(protection) => protection,
            Err(what) => {
                ui.set_problem(say(what, rtl));
                return;
            }
        };
        {
            let mut s = session.borrow_mut();
            if s.edit_session_mut().protect(Some(protection)).is_err() {
                ui.set_problem(say(NOT_ALLOWED, rtl));
                return;
            }
            ui.set_on(true);
            sync_organizer_ui(&win, &s);
        }
        ui.invoke_close();
        win.invoke_focus_viewer();
        win.invoke_organize_save(true, win.get_allow_decrypt_save());
    });
    let weak = win.as_weak();
    let session = Rc::clone(state);
    let busy = Arc::clone(installing);
    ui.on_remove(move || {
        let Some(win) = weak.upgrade() else { return };
        if busy.load(Ordering::SeqCst) {
            return;
        }
        let ui = win.global::<Protecting>();
        {
            let mut s = session.borrow_mut();
            // Taking one away is never refused.
            let _ = s.edit_session_mut().protect(None);
            ui.set_on(false);
            sync_organizer_ui(&win, &s);
        }
        ui.invoke_close();
        win.set_error_text("".into());
        win.set_status(say(
            (
                "The next file you save has no password.",
                "الملف التالي الذي تحفظه سيكون بلا كلمة مرور.",
            ),
            win.get_rtl(),
        ));
    });
}
