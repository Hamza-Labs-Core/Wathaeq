// SPDX-License-Identifier: MPL-2.0
//! The terminal of a program that has none of its own.
//!
//! On Windows the app is built for the GUI subsystem, so that starting it
//! from the Start menu, or by opening a file, shows no console window. Such
//! a program starts with no standard output and no standard error, unless
//! they were redirected. So:
//!
//! - [`attach`] joins the terminal the app was started from, where there is
//!   one, and the output of the command line goes there as before. A stream
//!   that was redirected to a file or a pipe is left as it is.
//! - [`fail`] reports the error that ends a start of the window. With
//!   nowhere to write it, it shows it in a message box: the app never
//!   just fails to appear.
//!
//! Elsewhere there is nothing to attach, and errors go to standard error.
//!
//! This crate holds the only `unsafe` code of the desktop app: the calls of
//! the system for the console and the message box. The app itself forbids
//! `unsafe`.
//!
//! The shell does not wait for a GUI program, so in a terminal its prompt
//! comes back before the output does. `start /wait`, a pipe or a redirection
//! waits for it.

#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};

/// Standard error leads nowhere, so an error needs a message box.
#[cfg(windows)]
static SILENT: AtomicBool = AtomicBool::new(false);

/// Joins the terminal of the parent, where there is one. Call it first.
pub fn attach() {
    #[cfg(windows)]
    SILENT.store(!windows::attach(), Ordering::Relaxed);
}

/// Reports the error that keeps the window of `app` from opening: on
/// standard error, and in a message box when that leads nowhere.
pub fn fail(app: &str, message: &str) {
    eprintln!("{message}");
    #[cfg(windows)]
    if SILENT.load(Ordering::Relaxed) {
        windows::message(app, message);
    }
    #[cfg(not(windows))]
    let _ = app;
}

#[cfg(windows)]
mod windows {
    use std::{ffi::c_void, fs::OpenOptions, os::windows::io::IntoRawHandle, ptr::null_mut};

    type Handle = *mut c_void;
    // STD_INPUT_HANDLE, STD_OUTPUT_HANDLE and STD_ERROR_HANDLE.
    const INPUT: u32 = -10i32 as u32;
    const OUTPUT: u32 = -11i32 as u32;
    const ERROR: u32 = -12i32 as u32;
    /// ATTACH_PARENT_PROCESS.
    const PARENT: u32 = u32::MAX;
    /// MB_ICONERROR | MB_SETFOREGROUND.
    const ERROR_BOX: u32 = 0x10 | 0x1_0000;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(process: u32) -> i32;
        fn GetStdHandle(which: u32) -> Handle;
        fn SetStdHandle(which: u32, handle: Handle) -> i32;
        fn GetFileType(handle: Handle) -> u32;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn MessageBoxW(owner: Handle, text: *const u16, caption: *const u16, kind: u32) -> i32;
    }

    /// The standard handle, when it leads somewhere: a file, a pipe or a
    /// console. A GUI program can be handed a number that is no handle of
    /// its own, which has no file type.
    fn stream(which: u32) -> Option<Handle> {
        // SAFETY: both calls only read; a handle that is not one is refused.
        unsafe {
            let handle = GetStdHandle(which);
            (!handle.is_null() && handle as isize != -1 && GetFileType(handle) != 0)
                .then_some(handle)
        }
    }

    /// Joins the console of the parent and points at it every standard
    /// stream that led nowhere. Says whether standard error leads somewhere.
    pub fn attach() -> bool {
        let streams = [INPUT, OUTPUT, ERROR].map(|which| (which, stream(which)));
        // SAFETY: takes no pointer; it fails when the parent has no console.
        if streams.iter().any(|(_, open)| open.is_none()) && unsafe { AttachConsole(PARENT) } != 0 {
            for (which, open) in streams {
                let handle = open.or_else(|| {
                    let name = if which == INPUT { "CONIN$" } else { "CONOUT$" };
                    let console = OpenOptions::new().read(true).write(true).open(name);
                    // The handle is the stream of the process from here on.
                    console.ok().map(IntoRawHandle::into_raw_handle)
                });
                if let Some(handle) = handle {
                    // SAFETY: the handle is open, and stays open: a stream
                    // the process was started with, or the console above.
                    unsafe { SetStdHandle(which, handle) };
                }
            }
        }
        stream(ERROR).is_some()
    }

    /// Shows the error in a message box titled with the name of the app.
    pub fn message(app: &str, text: &str) {
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let (text, caption) = (wide(text), wide(app));
        // SAFETY: both strings end in a NUL and outlive the call; the box
        // has no owner window.
        unsafe { MessageBoxW(null_mut(), text.as_ptr(), caption.as_ptr(), ERROR_BOX) };
    }
}
