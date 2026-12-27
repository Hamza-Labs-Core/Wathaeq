// SPDX-License-Identifier: MPL-2.0
//! A copy of the open file that takes less room, as a new file. The open file is never written to.

use super::parts::{done, failed, name_of, not_written, say, unclear, PartsWriter, Said};
use super::{tabs::TabSet, ExportFlightGuard, Markup, Session, Shrinking, ViewerWindow};
use slint::{ComponentHandle, Weak};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use wathaeq_core::{EditSession, Error, Smaller};

/// Show what is known about the open file.
pub(crate) fn sync(win: &ViewerWindow, session: &Session) {
    win.global::<Shrinking>()
        .set_signed(is_signed(&session.edit));
}

fn is_signed(edit: &EditSession) -> bool {
    let report = edit.base_document().security_report();
    !report.signatures.is_empty()
}

/// A size in megabytes, or in kilobytes when it is `small`.
fn size(bytes: usize, small: bool, rtl: bool) -> String {
    let bytes = bytes as f64;
    match (small, rtl) {
        (true, false) => format!("{:.0} KB", (bytes / 1e3).ceil()),
        (true, true) => format!("{:.0} كيلوبايت", (bytes / 1e3).ceil()),
        (false, false) => format!("{:.1} MB", bytes / 1e6),
        (false, true) => format!("{:.1} ميغابايت", bytes / 1e6),
    }
}

fn made(path: &Path, new: &Smaller, signed: bool) -> Said {
    let name = name_of(path);
    // Megabytes when both are large enough to tell them apart that way.
    let small = new.bytes.len() < 1_000_000 || new.before - new.bytes.len() < 100_000;
    let [en, ar] =
        [false, true].map(|rtl| [new.bytes.len(), new.before].map(|bytes| size(bytes, small, rtl)));
    let mut en = format!("Saved {name}: {} instead of {}.", en[0], en[1]);
    let mut ar = format!("حُفظت النسخة في {name}. حجمها {} بدلًا من {}.", ar[0], ar[1]);
    if signed {
        en += " It is not signed.";
        ar += " وهي غير موقّعة.";
    }
    unclear(done(en, ar), new.unclear)
}

fn not_made(err: &Error) -> Said {
    match err {
        Error::Cancelled => done(
            "Stopped. No new file was made.".into(),
            "أُوقف العمل، ولم يُنشأ أي ملف جديد.".into(),
        ),
        err => failed(
            &format!("The smaller copy couldn't be made ({err})."),
            "تعذّر إنشاء نسخة أصغر من هذا المستند.",
        ),
    }
}

/// Everything a copy is made from.
struct Job {
    flatten: bool,
    scans: Option<Vec<usize>>,
    edit: EditSession,
    consent: bool,
    source: PathBuf,
    writer: Arc<dyn PartsWriter>,
    stop: Arc<AtomicBool>,
}

impl Job {
    fn run(&self, show: &mut dyn FnMut(f32)) -> Said {
        if let Some(pages) = &self.scans {
            let (copy, count) = match wathaeq_render::ocr::searchable(
                &self.edit,
                pages,
                self.consent,
                &self.stop,
                show,
            ) {
                Ok(Some(result)) => result,
                Ok(None) => {
                    return done(
                        "No scanned text recognized. No copy made.".into(),
                        "لم يُتعرّف على نص ممسوح. لم تُنشأ نسخة.".into(),
                    )
                }
                Err(Error::Cancelled) => return not_made(&Error::Cancelled),
                Err(_) => {
                    return failed(
                        "Couldn’t create the searchable PDF.",
                        "تعذّر إنشاء ملف قابل للبحث.",
                    )
                }
            };
            if self.stop.load(Ordering::Relaxed) {
                return not_made(&Error::Cancelled);
            }
            return match self.writer.searchable(&self.source, &copy.bytes) {
                Ok(path) => {
                    let name = name_of(&path);
                    unclear(
                        done(
                            format!(
                                "Recognized text on {count} scanned pages. Open {name} to search."
                            ),
                            format!("عدد الصفحات التي تعرّفنا على نصها {count}. افتح {name} للبحث."),
                        ),
                        copy.unclear,
                    )
                }
                Err(err) => not_written(&err),
            };
        }
        if self.flatten {
            tracing::debug!("Starting flattened PDF export");
            let bytes = match self.edit.flattened(self.consent, &self.stop, show) {
                Ok(bytes) => bytes,
                Err(Error::Cancelled) => return not_made(&Error::Cancelled),
                Err(_) => {
                    tracing::warn!("Flattened PDF export failed before writing");
                    return failed(
                        "Couldn’t safely flatten all comments and fields. No file was made.",
                        "تعذّر تثبيت كل التعليقات والحقول بأمان. لم يُنشأ أي ملف.",
                    );
                }
            };
            if self.stop.load(Ordering::Relaxed) {
                return not_made(&Error::Cancelled);
            }
            return match self.writer.flattened(&self.source, &bytes) {
                Ok(path) => {
                    tracing::debug!("Saved flattened PDF copy");
                    let name = name_of(&path);
                    done(
                        format!("Saved flattened copy {name}."),
                        format!("حُفظت النسخة الثابتة في {name}."),
                    )
                }
                Err(err) => not_written(&err),
            };
        }
        let new = match self.edit.smaller(self.consent, &self.stop, show) {
            Ok(new) => new,
            Err(err) => return not_made(&err),
        };
        // A few bytes less are not worth another file.
        if new.bytes.len() > new.before / 100 * 99 {
            return done(
                "This file is already as small as Wathaeq can make it. No new file was made."
                    .into(),
                "لا تستطيع وثائق جعل هذا الملف أصغر. لم يُنشأ أي ملف جديد.".into(),
            );
        }
        if self.stop.load(Ordering::Relaxed) {
            return not_made(&Error::Cancelled);
        }
        match self.writer.smaller(&self.source, &new.bytes) {
            Ok(path) => made(&path, &new, is_signed(&self.edit)),
            Err(err) => not_written(&err),
        }
    }
}

struct Shrinker {
    tabs: std::rc::Weak<TabSet>,
    weak: Weak<ViewerWindow>,
    writer: Arc<dyn PartsWriter>,
    stop: RefCell<Arc<AtomicBool>>,
}

impl Shrinker {
    fn start(&self, flatten: bool, scope: Option<i32>) -> Result<(), Option<Said>> {
        let win = self.weak.upgrade().ok_or(None)?;
        let tabs = self.tabs.upgrade().ok_or(None)?;
        let ui = win.global::<Shrinking>();
        if ui.get_busy() {
            return Err(None);
        }
        let (source, state) = tabs.showing().ok_or(None)?;
        if win.invoke_finish_typing() || !win.global::<Markup>().get_question().is_empty() {
            return Err(None);
        }
        let consent = win.get_allow_decrypt_save();
        let edit = {
            let s = state.borrow();
            if s.edit.requires_decrypt_consent() && !consent && s.edit.protection().is_none() {
                return Err(Some(failed(
                    "This file is encrypted and the new file would not be. Give it a password with “File password”, or turn on “Confirm saving an unencrypted Compact copy”.",
                    "هذا الملف مشفّر، والملف الجديد لن يكون مشفّرًا. عيّن له كلمة مرور من «كلمة مرور للملف»، أو فعّل «تأكيد حفظ نسخة غير مشفرة بوضع مضغوط».",
                )));
            }
            s.edit.snapshot()
        };
        let scans = scope.map(|choice| match choice {
            0 => vec![(win.get_current_page().max(1) - 1) as usize],
            1 => state.borrow().selected_pages.iter().copied().collect(),
            _ => (0..edit.page_count()).collect(),
        });
        if scans.as_ref().is_some_and(Vec::is_empty) {
            return Err(Some(failed("Select pages first.", "حدّد الصفحات أولًا.")));
        }
        ui.set_recognizing(scans.is_some());
        let job = Job {
            scans,
            flatten,
            consent,
            edit,
            source,
            writer: Arc::clone(&self.writer),
            stop: Arc::default(),
        };
        self.stop.replace(Arc::clone(&job.stop));
        ui.set_flattening(flatten);
        ui.set_done(0.0);
        ui.set_busy(true);
        win.set_error_text("".into());
        win.set_status("".into());
        // An update waits until the file is written.
        let flight = ExportFlightGuard::enter(tabs.exports(), &job.stop);
        let weak = self.weak.clone();
        let spawned = std::thread::Builder::new()
            .name("wathaeq-smaller".into())
            .spawn(move || {
                let mut shown = 0.0;
                let told = weak.clone();
                let mut show = |so_far: f32| {
                    if so_far - shown >= 0.01 {
                        shown = so_far;
                        let _ = told.upgrade_in_event_loop(move |win| {
                            win.global::<Shrinking>().set_done(so_far);
                        });
                    }
                };
                // Whatever happens, the window must not wait for ever.
                let work = std::panic::AssertUnwindSafe(|| job.run(&mut show));
                let said = std::panic::catch_unwind(work).unwrap_or_else(|_| {
                    not_made(&Error::InvalidPdf(
                        "something unexpected in the file".into(),
                    ))
                });
                drop(flight);
                let _ = weak.upgrade_in_event_loop(move |win| {
                    win.global::<Shrinking>().set_busy(false);
                    say(&win, said);
                });
            });
        if spawned.is_err() {
            ui.set_busy(false);
            return Err(Some(failed(
                "The new file couldn't be made: the computer is too busy.",
                "تعذّر إنشاء الملف الجديد لأن الجهاز مشغول.",
            )));
        }
        Ok(())
    }
}

/// Let the window make smaller copies, written by `writer`.
pub(crate) fn set_writer(tabs: &Rc<TabSet>, win: &ViewerWindow, writer: Arc<dyn PartsWriter>) {
    let shrinker = Rc::new(Shrinker {
        tabs: Rc::downgrade(tabs),
        weak: win.as_weak(),
        writer,
        stop: RefCell::default(),
    });
    let ui = win.global::<Shrinking>();
    ui.set_available(true);
    let s = Rc::clone(&shrinker);
    ui.on_start(move || {
        if let (Err(Some(said)), Some(win)) = (s.start(false, None), s.weak.upgrade()) {
            say(&win, said);
        }
    });
    let s = Rc::clone(&shrinker);
    ui.on_flatten(move || {
        if let (Err(Some(said)), Some(win)) = (s.start(true, None), s.weak.upgrade()) {
            say(&win, said);
        }
    });
    let s = Rc::clone(&shrinker);
    ui.on_recognize(move |scope| {
        if let (Err(Some(said)), Some(win)) = (s.start(false, Some(scope)), s.weak.upgrade()) {
            say(&win, said);
        }
    });
    ui.on_cancel(move || shrinker.stop.borrow().store(true, Ordering::Relaxed));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_told_apart() {
        assert_eq!(size(8_440_000, false, false), "8.4 MB");
        assert_eq!(size(340_001, true, false), "341 KB");
        assert_eq!(size(2_100_000, false, true), "2.1 ميغابايت");
    }
}
