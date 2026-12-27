// SPDX-License-Identifier: MPL-2.0
//! A new PDF has a tab identity but no file to reopen or overwrite.
use super::{name, waiting, Session, Tab, TabSet, Tabs, ViewerWindow};
use slint::{ComponentHandle, SharedString, VecModel};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{mpsc, Arc};
use wathaeq_core::{create, Error, PageSize, Result};

impl TabSet {
    pub(crate) fn untitled(&self) -> bool {
        self.current
            .get()
            .is_some_and(|i| self.tabs.borrow()[i].untitled)
    }

    /// Review the system picker's order before making a page for each picture.
    pub fn start_pictures(&self, paths: Vec<PathBuf>) {
        let Some(win) = self.free_window() else {
            return;
        };
        if paths.is_empty() {
            return;
        }
        self.pictures.replace(paths);
        self.picture_names(&win);
        let ui = win.global::<Tabs>();
        ui.set_pictures(true);
        ui.set_creating(true);
    }

    fn picture_names(&self, win: &ViewerWindow) {
        let rows: Vec<SharedString> = self
            .pictures
            .borrow()
            .iter()
            .enumerate()
            .map(|(i, p)| format!("{} · \u{2068}{}\u{2069}", i + 1, name(p)).into())
            .collect();
        win.global::<Tabs>()
            .set_picture_names(Rc::new(VecModel::from(rows)).into());
    }

    pub(super) fn bind_creation(self: &Rc<Self>, win: &ViewerWindow) {
        let ui = win.global::<Tabs>();
        let set = Rc::clone(self);
        ui.on_move_picture(move |at, by| {
            let Some(win) = set.free_window() else { return };
            let mut paths = set.pictures.borrow_mut();
            let to = at.saturating_add(by) as usize;
            if (at as usize) < paths.len() && to < paths.len() {
                paths.swap(at as usize, to);
                drop(paths);
                set.picture_names(&win);
            }
        });
        let set = Rc::clone(self);
        ui.on_create_pdf(move |paper, landscape, count, mm, fit| {
            let Some(win) = set.free_window() else { return };
            let size = match paper {
                1 => PageSize::Letter,
                2 => PageSize::Legal,
                3 => PageSize::Custom(841.89, 1190.55),
                4 => PageSize::Custom(419.53, 595.28),
                _ => PageSize::A4,
            };
            let limits = set.limits;
            let size = match size.dimensions(limits) {
                Ok((w, h)) if landscape => PageSize::Custom(h, w),
                _ => size,
            };
            if count != 0 {
                return set.created(create::blank(count as usize, size, limits), vec![]);
            }
            let paths = set.pictures.take();
            if paths.is_empty() {
                return;
            }
            let files = paths.clone();
            let (tx, from) = mpsc::channel();
            let progress = Arc::<waiting::Progress>::default();
            let sign = Arc::clone(&progress);
            let _ = std::thread::Builder::new().spawn(move || {
                let input = files.iter().map(|path| {
                    sign.work(false);
                    let file = crate::read_in_steps(path, limits, || sign.step());
                    sign.work(true);
                    file
                });
                let paper = (!fit).then_some((size, mm as f32 * 72. / 25.4));
                let _ = tx.send(create::pictures(input, paper, limits));
            });
            let answer = waiting::Answer {
                from,
                progress,
                lost: Err(Error::InvalidPdf("picture import interrupted".into())),
            };
            let tabs = Rc::clone(&set);
            waiting::start(
                &win,
                paths.clone(),
                answer,
                || false,
                move |wait, result| {
                    wait.stop();
                    tabs.created(result, paths);
                },
            );
        });
    }

    fn created(self: &Rc<Self>, bytes: Result<Vec<u8>>, paths: Vec<PathBuf>) {
        let Some(win) = self.free_window() else {
            return;
        };
        let n = self.serial.get() + 1;
        let title = if win.get_rtl() {
            format!("بلا عنوان {n}.pdf")
        } else {
            format!("Untitled {n}.pdf")
        };
        let result =
            bytes.and_then(|data| Session::open_with_limits(data, self.limits, title.clone()));
        let mut session = match result {
            Ok(session) => session,
            Err(error) => {
                let message = if win.get_rtl() {
                    format!("تعذّر إنشاء ملف PDF. {error}")
                } else {
                    format!("Could not create PDF. {error}")
                };
                win.set_error_text(message.into());
                return;
            }
        };
        if !self.leave() {
            return;
        }
        self.drop_question();
        self.serial.set(n);
        session.edit.mark_new();
        for path in paths {
            session.record_contributing_path(path);
        }
        let path = PathBuf::from(".wathaeq-unsaved").join(&title);
        let mut tab = Tab::new(path.clone(), self.held(&path, session));
        tab.untitled = true;
        let at = self.tabs.borrow().len();
        self.tabs.borrow_mut().push(tab);
        self.show(at);
        let count = win.get_pages();
        let pages = if count == 1 {
            "1 page".to_owned()
        } else {
            format!("{count} pages")
        };
        let message = if win.get_rtl() {
            format!("تم إنشاء {title}. عدد الصفحات {count}. اختر «حفظ باسم» لحفظه.")
        } else {
            format!("Created {title} with {pages}. Choose Save As to keep it.")
        };
        win.set_status(message.into());
        win.invoke_focus_viewer();
    }
}
