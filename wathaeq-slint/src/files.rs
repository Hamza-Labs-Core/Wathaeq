// SPDX-License-Identifier: MPL-2.0
//! Files chosen in the dialog of the system or dropped on the window: opened as tabs, inserted
//! between the pages, or put on the merge list.

use super::adding::Added;
use super::waiting::Progress;
use super::{
    parse_page_list_ordered, read_in_steps, Attached, CloseQuestion, Comparing, Dropping,
    ExportQuestion, Markup, MergeQueueItem, PrintState, Protecting, RecentFiles, Redacting,
    Session, TabSet, ViewerWindow,
};
use maktab_kit::drops::Drag;
use slint::{ComponentHandle, LogicalPosition};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use wathaeq_core::{Document, Error, Limits};

impl MergeQueueItem {
    /// Read a file, with the pages of `range` or all of them.
    pub(crate) fn read(
        path: &Path,
        range: &str,
        limits: Limits,
        progress: &Progress,
    ) -> Result<Self, Error> {
        let label = path.file_name().map(|n| n.to_string_lossy().into_owned());
        let bytes = read_in_steps(path, limits, || progress.step())?;
        // The rest needs no drive.
        progress.work(true);
        let range = range.trim();
        let pages = if range.is_empty() {
            None
        } else if bytes.starts_with(b"%PDF-") {
            let count = Document::open(bytes.clone(), limits)?.page_count();
            Some(parse_page_list_ordered(range, count)?)
        } else {
            return Err(Error::InvalidPdf(
                "page range selection is only supported for PDF files".to_string(),
            ));
        };
        Ok(Self {
            label: label.unwrap_or_else(|| "Document".to_string()),
            bytes: Arc::from(bytes),
            password: String::new(),
            pages,
            source_path: Some(path.to_path_buf()),
        })
    }
}

/// What went wrong with one of several files. The name can be in another direction.
pub(crate) fn about(path: &Path, err: impl std::fmt::Display) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    format!("\u{2068}{}\u{2069}: {err}", name.to_string_lossy())
}

/// Why a picture does not open in a tab, or what is wrong with another file.
pub(crate) fn not_a_document(path: &Path, err: String, rtl: bool) -> String {
    let kind = path.extension().unwrap_or_default().to_string_lossy();
    let kinds = ["png", "jpg", "jpeg", "webp", "tif", "tiff"];
    if !kinds.iter().any(|known| kind.eq_ignore_ascii_case(known)) {
        return err;
    }
    if rtl {
        "هذه صورة. لإضافتها إلى مستند مفتوح، انتقل إلى وضع التنظيم وأفلتها بين الصفحات."
    } else {
        "This is a picture. To add it to an open document, go to Organize mode and drop it between the pages."
    }
    .to_string()
}

pub(crate) fn one_range(paths: &[PathBuf], range: &str, rtl: bool) -> Result<(), String> {
    if paths.len() < 2 || range.trim().is_empty() {
        return Ok(());
    }
    Err(if rtl {
        "نطاق الصفحات لملف واحد فقط. أفرغه، أو اختر ملفًا واحدًا."
    } else {
        "A page range is for one file only. Clear it, or choose one file."
    }
    .to_string())
}

impl Session {
    pub(crate) fn replace_file(
        &mut self,
        mut items: Vec<MergeQueueItem>,
        targets: &[usize],
        rtl: bool,
    ) -> Result<usize, String> {
        let mismatch = if rtl {
            "اختر ملف PDF واحدًا وعددًا من الصفحات يساوي عدد الصفحات المحددة."
        } else {
            "Choose one PDF with as many source pages as selected pages."
        };
        let Some(item) = items.pop() else {
            return Err(mismatch.into());
        };
        if !items.is_empty() || targets.is_empty() || !item.bytes.starts_with(b"%PDF-") {
            return Err(mismatch.into());
        }
        let doc = Arc::new(
            Document::open(item.bytes.to_vec(), self.edit.limits()).map_err(|e| e.to_string())?,
        );
        let pages = item
            .pages
            .unwrap_or_else(|| (0..doc.page_count()).collect());
        if pages.len() != targets.len() {
            return Err(mismatch.into());
        }
        self.edit
            .replace_pages(targets, doc, &pages)
            .map_err(|e| e.to_string())?;
        if let Some(path) = item.source_path {
            self.record_contributing_path(path);
        }
        Ok(pages.len())
    }

    /// Insert a PDF, or the chosen pages of it, or a picture in front of page `at`.
    fn insert_file(&mut self, item: MergeQueueItem, at: usize) -> Result<usize, Error> {
        let bytes = item.bytes.to_vec();
        let added = if bytes.starts_with(b"%PDF-") {
            self.organize_insert_pdf_bytes(bytes, None, item.pages.as_deref(), at)?
        } else {
            self.organize_insert_image_bytes(&bytes, at)?;
            1
        };
        if let Some(path) = item.source_path {
            self.record_contributing_path(path);
        }
        Ok(added)
    }

    /// Pages come into the document, so that whatever belongs to another page moves along with it.
    /// The number is that of the files, see [`Added`].
    pub(crate) fn add_pages<E>(
        &mut self,
        at: usize,
        number: u64,
        add: impl FnOnce(&mut Self) -> Result<usize, E>,
    ) -> Result<usize, E> {
        // Otherwise there is another change that does not show yet.
        let known = self.edit.revision() == self.doc_revision;
        let count = self.keep_selected(add)?;
        self.added = known.then(|| Added {
            revision: self.edit.revision(),
            at,
            count,
            number,
        });
        Ok(count)
    }

    /// The pages that are selected in the grid stay selected, wherever `change` puts them.
    pub(crate) fn keep_selected<T>(&mut self, change: impl FnOnce(&mut Self) -> T) -> T {
        let edit = &self.edit;
        let selected: HashSet<u64> = self
            .selected_pages
            .iter()
            .filter_map(|page| edit.page_id(*page))
            .collect();
        let anchor = self.organizer_anchor.and_then(|page| edit.page_id(page));
        let done = change(self);
        if !selected.is_empty() || anchor.is_some() {
            let places = self.edit.page_places().into_iter().enumerate();
            self.selected_pages = places
                .filter(|(_, place)| selected.contains(&place.id()))
                .map(|(page, _)| page)
                .collect();
            self.organizer_anchor = anchor.and_then(|id| self.edit.page_with_id(id));
        }
        done
    }

    /// Insert files that were read, in this order in front of page `at`, all of them as one change
    /// or none.
    pub(crate) fn insert_files(
        &mut self,
        mut items: Vec<MergeQueueItem>,
        at: usize,
    ) -> Result<usize, String> {
        let at = at.min(self.edit.page_count());
        if items.len() == 1 {
            let item = items.remove(0);
            return self.insert_file(item, at).map_err(|e| e.to_string());
        }
        // The list has the checks for several files. What is on it already stays as it is.
        let list = std::mem::take(&mut self.merge_queue);
        let done = self
            .add_to_list(items)
            .and_then(|()| self.merge_queue_apply(at).map_err(|e| self.blame(&e)));
        self.merge_queue = list;
        done
    }

    /// Put files that were read on the merge list in this order, all of them or none.
    pub(crate) fn queue_files(&mut self, items: Vec<MergeQueueItem>) -> Result<(), String> {
        let before = self.merge_queue.len();
        let done = self.add_to_list(items);
        if done.is_err() {
            self.merge_queue.truncate(before);
        }
        done
    }

    fn add_to_list(&mut self, items: Vec<MergeQueueItem>) -> Result<(), String> {
        let many = items.len() > 1;
        for item in items {
            let path = item.source_path.clone();
            self.merge_queue_add(item)
                .map_err(|err| match path.filter(|_| many) {
                    Some(path) => about(&path, err),
                    None => err.to_string(),
                })?;
        }
        Ok(())
    }

    /// Name the file on the list that cannot be opened, if that is what went wrong.
    fn blame(&self, err: &Error) -> String {
        let limits = self.edit.limits();
        let broken = |item: &&MergeQueueItem| {
            item.bytes.starts_with(b"%PDF-") && Document::open(item.bytes.to_vec(), limits).is_err()
        };
        let item = self.merge_queue.iter().find(broken);
        match item.and_then(|item| item.source_path.as_deref()) {
            Some(path) => about(path, err),
            None => err.to_string(),
        }
    }
}

impl TabSet {
    /// Insert files in the document that is showing, in front of page `at`, or put them on its
    /// merge list.
    pub fn add_files(&self, paths: Vec<PathBuf>, range: &str, at: Option<usize>) {
        self.add_at(paths, range, at.map_or(-1, |at| at as i32));
    }

    /// Replace the selected pages with pages from the chosen PDF.
    pub fn replace_from_pdf(&self, path: PathBuf, range: &str) {
        self.add_at(vec![path], range, -2);
    }

    fn add_at(&self, paths: Vec<PathBuf>, range: &str, at: i32) {
        let (Some(win), Some((_, state))) = (self.window(), self.showing()) else {
            return;
        };
        state.borrow_mut().chosen = paths;
        win.invoke_organize_add_files(range.into(), at);
    }

    /// Let people drop files on the window.
    #[cfg(feature = "winit")]
    pub fn take_drops(self: &Rc<Self>) {
        if let Some(win) = self.window() {
            let tabs = Rc::clone(self);
            crate::shared::listen(&win, move |_, drag| tabs.drag(drag));
        }
    }

    /// Files are dragged over the window or let go on it.
    pub fn drag(self: &Rc<Self>, drag: Drag) {
        let Some(win) = self.window() else { return };
        // Nothing changes while an update is being installed, or behind a question.
        let closed = self.installing() || question(&win);
        let ui = win.global::<Dropping>();
        match drag {
            Drag::Over(at) if !closed => over(&win, at),
            Drag::Over(_) | Drag::Left => ui.set_over(false),
            Drag::Dropped(paths, at) => {
                over(&win, at);
                ui.set_over(false);
                if closed {
                    return;
                }
                // Opening files ends a comparison, also before a slow drive answers. The window then
                // shows what it says about them.
                let comparing = win.global::<Comparing>();
                if comparing.get_open() {
                    comparing.invoke_close();
                    win.invoke_focus_viewer();
                }
                match usize::try_from(ui.get_page()) {
                    Ok(page) => self.add_files(paths, "", Some(page)),
                    Err(_) => self.open_all(paths),
                }
            }
        }
    }
}

/// A question or a report waits for an answer.
pub(crate) fn waits_for_answer(win: &ViewerWindow) -> bool {
    win.global::<CloseQuestion>().get_asks()
        || win.global::<ExportQuestion>().get_open()
        || !win.global::<Redacting>().get_report().is_empty()
        || !win.global::<Markup>().get_question().is_empty()
        || !win.global::<RecentFiles>().get_missing().is_empty()
        || !win.global::<Attached>().get_title().is_empty()
}

/// The same, or the document is being printed, or someone is typing a password, which another file
/// would interrupt.
fn question(win: &ViewerWindow) -> bool {
    waits_for_answer(win)
        || win.global::<PrintState>().get_open()
        || win.global::<Protecting>().get_open()
        || win.get_password_started()
        // The file to compare with needs its password.
        || win.global::<Comparing>().get_locked()
        || !win.get_pending_link_url().is_empty()
}

/// The same, or two files are compared, which ends when another file shows, or the window is about
/// to close.
pub(crate) fn asking(win: &ViewerWindow) -> bool {
    question(win) || crate::close::settles(win) || win.global::<Comparing>().get_open()
}

fn over(win: &ViewerWindow, at: Option<LogicalPosition>) {
    let ui = win.global::<Dropping>();
    match at {
        Some(at) => win.invoke_drag_over(at.x, at.y),
        // The system does not say where: in front of the selected page, as the button does.
        None => {
            // The pages behind two files that are compared cannot be seen.
            let organize = win.get_organize_mode() && !win.global::<Comparing>().get_open();
            ui.set_page(if organize { win.get_preview_page_index() } else { -1 });
            ui.set_at_end(false);
        }
    }
    ui.set_over(true);
}
