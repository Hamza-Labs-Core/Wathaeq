// SPDX-License-Identifier: MPL-2.0
//! New files out of some of the pages: extracting them, or splitting the whole document. The
//! open file is never written to.

use super::{tabs::TabSet, ExportFlightGuard, Splitting, ViewerWindow};
use slint::{ComponentHandle, Weak};
use std::cell::{Cell, RefCell};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use wathaeq_core::{
    extract_pages_checked, parse_page_list_ordered, plan_parts, split_document, Document, Error,
    SplitBy,
};

/// Bytes in a megabyte, as mail services count their limits.
const MEGABYTE: f64 = 1_000_000.0;
/// Longest file name taken from a title, in bytes. Every system allows 255.
const LONGEST_NAME: usize = 160;

/// Where new files go. Nothing here may ever replace a file that exists.
pub trait PartsWriter: Send + Sync {
    /// Write the pages taken out of `source` as one new file, and tell which.
    fn extracted(&self, source: &Path, bytes: &[u8]) -> std::io::Result<PathBuf>;
    /// Write `source` without what was blacked out as one new file, and tell which.
    fn redacted(&self, source: &Path, bytes: &[u8]) -> std::io::Result<PathBuf>;
    /// Write a copy of `source` that takes less room as one new file, and tell which.
    fn smaller(&self, source: &Path, bytes: &[u8]) -> std::io::Result<PathBuf>;
    /// Save searchable pages in a new file without replacing any existing file.
    fn searchable(&self, _source: &Path, _bytes: &[u8]) -> std::io::Result<PathBuf> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    /// Save fixed appearances in a new file without replacing any existing file.
    fn flattened(&self, _source: &Path, _bytes: &[u8]) -> std::io::Result<PathBuf> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    /// Ask for a new destination. Cancelling leaves the source alone.
    fn choose_clean_copy(&self, _win: &ViewerWindow, _source: &Path, then: super::Chosen) {
        then(None);
    }
    fn write_clean_copy(&self, _path: &Path, _bytes: &[u8]) -> std::io::Result<()> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    /// Publish an Office, certificate-protected or archival copy beside the source.
    fn exported(&self, _source: &Path, _suffix: &str, _bytes: &[u8]) -> std::io::Result<PathBuf> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    /// Save UTF-8 text under a fresh name.
    fn text(&self, _source: &Path, _bytes: &[u8]) -> std::io::Result<PathBuf> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    /// Make a fresh folder for embedded pictures.
    fn pictures(&self, source: &Path) -> std::io::Result<PathBuf> {
        self.folder(source)
    }
    /// Make a new empty folder for the parts of `source`.
    fn folder(&self, source: &Path) -> std::io::Result<PathBuf>;
    /// Write one part in that folder.
    fn part(&self, folder: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()>;
    /// Take away the parts written in that folder, because the rest will not follow. A part that
    /// was changed since stays, and so does a folder that is not empty then.
    fn abandon(&self, folder: &Path, names: &[String]);
}

/// A number typed with either kind of digits.
pub(crate) fn number(text: &str) -> Option<f64> {
    let plain: String = text
        .trim()
        .chars()
        .map(|c| match c {
            '٠'..='٩' => char::from(b'0' + (c as u32 - '٠' as u32) as u8),
            '٫' | ',' => '.',
            c => c,
        })
        .collect();
    // 1,000 is a thousand to some and one to others.
    if text
        .trim()
        .rsplit_once(',')
        .is_some_and(|(_, after)| after.len() == 3)
    {
        return None;
    }
    let digits = plain.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    plain.parse().ok().filter(|_| digits)
}

/// `text` as a file name on every system, without its extension.
fn clean(text: &str) -> String {
    let words = text
        .chars()
        .filter(|c| !matches!(*c, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '-',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect::<String>();
    let mut out = String::new();
    for word in words.split_whitespace() {
        if out.len() + word.len() + 1 > LONGEST_NAME && !out.is_empty() {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.extend(word.chars().scan(0, |len, c| {
            *len += c.len_utf8();
            (*len <= LONGEST_NAME).then_some(c)
        }));
    }
    out.trim_matches(['.', ' ']).to_string()
}

/// The name of the part at `index`, numbered so that the files sort in the order of the pages.
fn part_name(stem: &str, title: Option<&str>, index: usize, width: usize) -> String {
    let n = index + 1;
    match title.map(clean).filter(|t| !t.is_empty()) {
        Some(title) => format!("{n:0width$}-{title}.pdf"),
        None => format!("{}-{n:0width$}.pdf", clean(stem)),
    }
}

/// What came of it, said in the window.
pub(crate) struct Said {
    failed: bool,
    /// The files are there.
    made: bool,
    en: String,
    ar: String,
}

pub(crate) fn done(en: String, ar: String) -> Said {
    Said {
        failed: false,
        made: true,
        en,
        ar,
    }
}

pub(crate) fn failed(en: &str, ar: &str) -> Said {
    Said {
        failed: true,
        made: false,
        en: en.into(),
        ar: ar.into(),
    }
}

/// Said about a new file when something in it could not be read to its end.
pub(crate) const UNCLEAR: [&str; 2] = [
    "Part of it couldn't be read, so it may also contain content from other pages or from deleted ones.",
    "تعذّرت قراءة جزء منه، لذلك قد يبقى فيه محتوى من صفحات أخرى أو من صفحات محذوفة.",
];

/// Adds [`UNCLEAR`] when that is so.
pub(crate) fn unclear(mut said: Said, unclear: bool) -> Said {
    if unclear {
        for (text, more) in [&mut said.en, &mut said.ar].into_iter().zip(UNCLEAR) {
            text.push(' ');
            text.push_str(more);
        }
    }
    said
}

pub(crate) fn not_written(err: &std::io::Error) -> Said {
    let kind = err.kind();
    failed(
        &format!("The new files couldn't be saved next to this one ({kind:?})."),
        &format!("تعذّر حفظ الملفات الجديدة بجانب هذا الملف ({kind:?})."),
    )
}

fn stopped() -> Said {
    Said {
        made: false,
        ..done(
            "Stopped. No new files were kept.".into(),
            "أُوقف العمل، ولم تبقَ أي ملفات جديدة.".into(),
        )
    }
}

fn not_made(err: &Error) -> Said {
    failed(
        &format!("The new files couldn't be made ({err})."),
        "تعذّر إنشاء الملفات الجديدة من هذا المستند.",
    )
}

pub(crate) fn say(win: &ViewerWindow, said: Said) {
    let text = if win.get_rtl() { said.ar } else { said.en };
    if said.failed {
        win.set_status("".into());
        win.set_error_text(text.into());
    } else {
        win.set_error_text("".into());
        win.set_status(text.into());
    }
}

/// The name of a file or folder, kept apart from the text around it.
pub(crate) fn name_of(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    format!("\u{2068}{name}\u{2069}")
}

/// Everything a new file is made from.
struct Job {
    doc: Arc<Document>,
    source: PathBuf,
    writer: Arc<dyn PartsWriter>,
    stop: Arc<AtomicBool>,
}

impl Job {
    fn content(&self, pages: Option<&[usize]>, pictures: bool) -> Said {
        use wathaeq_core::{export_text, extract_embedded_images, TextExportFormat};
        if !pictures {
            let text = match export_text(&self.doc, pages, TextExportFormat::PlainText) {
                Ok(text) => text,
                Err(err) => return not_made(&err),
            };
            if self.stop.load(Ordering::Relaxed) {
                return stopped();
            }
            if text.trim().is_empty() {
                return done(
                    "No readable text found.".into(),
                    "لم يُعثر على نص قابل للقراءة.".into(),
                );
            }
            let count = pages.map_or_else(|| self.doc.page_count(), <[usize]>::len);
            return match self.writer.text(&self.source, text.as_bytes()) {
                Ok(path) => {
                    let name = name_of(&path);
                    done(
                        format!("Saved text in {name}. Pages: {count}."),
                        format!("حُفظ النص في {name}. عدد الصفحات: {count}."),
                    )
                }
                Err(err) => not_written(&err),
            };
        }
        let images = match extract_embedded_images(&self.doc, pages) {
            Ok(images) => images,
            Err(err) => return not_made(&err),
        };
        if self.stop.load(Ordering::Relaxed) {
            return stopped();
        }
        if images.is_empty() {
            return done(
                "No embedded pictures found.".into(),
                "لم يُعثر على صور مضمّنة.".into(),
            );
        }
        let folder = match self.writer.pictures(&self.source) {
            Ok(folder) => folder,
            Err(err) => return not_written(&err),
        };
        let mut names = Vec::new();
        for (i, image) in images.into_iter().enumerate() {
            if self.stop.load(Ordering::Relaxed) {
                self.writer.abandon(&folder, &names);
                return stopped();
            }
            let name = format!(
                "page-{:04}-{:04}.{}",
                image.page + 1,
                i + 1,
                image.format.extension()
            );
            if let Err(err) = self.writer.part(&folder, &name, &image.bytes) {
                self.writer.abandon(&folder, &names);
                return not_written(&err);
            }
            names.push(name);
        }
        let count = names.len();
        let name = name_of(&folder);
        done(
            format!("Saved pictures in {name}. Pictures: {count}."),
            format!("حُفظت الصور في {name}. عدد الصور: {count}."),
        )
    }

    fn extract(&self, pages: &[usize]) -> Said {
        let new = match extract_pages_checked(&self.doc, pages) {
            Ok(new) => new,
            Err(err) => return not_made(&err),
        };
        if self.stop.load(Ordering::Relaxed) {
            return stopped();
        }
        match self.writer.extracted(&self.source, &new.bytes) {
            Ok(path) => {
                let name = name_of(&path);
                let said = done(
                    format!("Saved the pages as {name}."),
                    format!("حُفظت الصفحات في {name}."),
                );
                unclear(said, new.unclear)
            }
            Err(err) => not_written(&err),
        }
    }

    /// `parts` is how many there will be, if that is known.
    fn split(&self, by: &SplitBy, parts: Option<usize>, mut show: impl FnMut(f32)) -> Said {
        let folder = match self.writer.folder(&self.source) {
            Ok(folder) => folder,
            Err(err) => return not_written(&err),
        };
        let stem = self
            .source
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy();
        let width = parts.map_or(3, |n| n.to_string().len().max(2));
        let mut names: Vec<String> = Vec::new();
        let mut trouble = None;
        let mut some_unclear = false;
        let result = split_document(&self.doc, by, |part, bytes, so_far| {
            if self.stop.load(Ordering::Relaxed) {
                return ControlFlow::Break(());
            }
            if parts.is_none() && names.is_empty() && so_far >= 1.0 {
                trouble = Some(failed(
                    "The whole file already fits in that size.",
                    "الملف كله لا يتجاوز هذا الحجم.",
                ));
                return ControlFlow::Break(());
            }
            let name = part_name(&stem, part.title.as_deref(), names.len(), width);
            if let Err(err) = self.writer.part(&folder, &name, &bytes) {
                trouble = Some(not_written(&err));
                return ControlFlow::Break(());
            }
            names.push(name);
            some_unclear |= part.unclear;
            show(so_far);
            ControlFlow::Continue(())
        });
        match (result, trouble) {
            (Ok(count), _) => {
                let folder = name_of(&folder);
                let said = done(
                    if count == 1 {
                        format!("Saved 1 file in the folder {folder}.")
                    } else {
                        format!("Saved {count} files in the folder {folder}.")
                    },
                    format!("حُفظت الملفات الجديدة في المجلد {folder}. عددها: {count}."),
                );
                if some_unclear {
                    let [en, ar] = [
                        "Part of the file couldn't be read, so some of the new files may also contain content from other pages.",
                        "تعذّرت قراءة جزء من الملف، لذلك قد يبقى في بعض الملفات الجديدة محتوى من صفحات أخرى.",
                    ];
                    return done(format!("{} {en}", said.en), format!("{} {ar}", said.ar));
                }
                said
            }
            (Err(err), trouble) => {
                self.writer.abandon(&folder, &names);
                match (trouble, err) {
                    (Some(said), _) => said,
                    (None, Error::Cancelled) => stopped(),
                    (None, err) => not_made(&err),
                }
            }
        }
    }
}

struct Cutter {
    tabs: std::rc::Weak<TabSet>,
    weak: Weak<ViewerWindow>,
    writer: Arc<dyn PartsWriter>,
    stop: RefCell<Arc<AtomicBool>>,
    /// The number of the last job.
    job: Cell<i32>,
}

fn report_content(win: &ViewerWindow) {
    let ui = win.global::<Splitting>();
    if ui.get_saving_content() {
        ui.set_saving_content(false);
        let error = win.get_error_text();
        ui.set_result_text(if error.is_empty() {
            win.get_status()
        } else {
            error
        });
    }
}

enum Extraction {
    Pages,
    Text,
    Pictures,
}

impl Cutter {
    /// The document as it is now, with its unsaved changes, and the selected pages.
    fn source(&self) -> Result<(PathBuf, Arc<Document>, Vec<usize>), Option<Said>> {
        let win = self.weak.upgrade().ok_or(None)?;
        let tabs = self.tabs.upgrade().ok_or(None)?;
        if win.global::<Splitting>().get_busy() {
            return Err(None);
        }
        let (path, state) = tabs.showing().ok_or(None)?;
        if win.invoke_finish_typing() || !win.global::<super::Markup>().get_question().is_empty() {
            return Err(None);
        }
        let mut s = state.borrow_mut();
        let encryption = &s.edit.base_document().security_report().encryption;
        // Bit 5 allows taking content out of the document.
        if encryption.binding().is_some_and(|p| p & 16 == 0) {
            return Err(Some(failed(
                "The author of this file doesn't allow taking pages out of it.",
                "لا يسمح صاحب هذا الملف باستخراج صفحات منه.",
            )));
        }
        if s.edit.requires_decrypt_consent() && !win.get_allow_decrypt_save() {
            return Err(Some(failed(
                "This file is encrypted and the new files would not be. If that is fine, turn on “Confirm saving an unencrypted Compact copy” first.",
                "هذا الملف مشفّر، والملفات الجديدة لن تكون مشفّرة. إن كان ذلك مناسبًا، فعّل أولًا «تأكيد حفظ نسخة غير مشفرة بوضع مضغوط».",
            )));
        }
        s.sync_live_document().map_err(|err| Some(not_made(&err)))?;
        let count = s.doc.page_count();
        let selected = s.selected_pages.iter().copied().filter(|p| *p < count);
        Ok((
            path,
            s.output_document().map_err(|err| Some(not_made(&err)))?,
            selected.collect(),
        ))
    }

    /// Do the work beside the window, which stays usable. `typed` is what the files are made of,
    /// if it was typed: the pages, or the lists. It is done with once they are there.
    fn start(
        &self,
        source: PathBuf,
        doc: Arc<Document>,
        work: impl FnOnce(&Job, &ExportFlightGuard, &mut dyn FnMut(f32)) -> Said + Send + 'static,
        typed: [String; 2],
    ) {
        let (Some(win), Some(tabs)) = (self.weak.upgrade(), self.tabs.upgrade()) else {
            return;
        };
        let job = Job {
            doc,
            source,
            writer: Arc::clone(&self.writer),
            stop: Arc::default(),
        };
        self.stop.replace(Arc::clone(&job.stop));
        let number = self.job.get().wrapping_add(1);
        self.job.set(number);
        if let Some((_, state)) = tabs.showing() {
            state.borrow_mut().aside.job = number;
        }
        let ui = win.global::<Splitting>();
        ui.set_result_text("".into());
        ui.set_done(0.0);
        ui.set_busy(true);
        let [pages, lists] = typed;
        ui.set_making_pages(pages.into());
        ui.set_making_lists(lists.into());
        win.set_error_text("".into());
        win.set_status("".into());
        // An update waits until the files are written.
        let flight = ExportFlightGuard::enter(tabs.exports(), &job.stop);
        let weak = self.weak.clone();
        let spawned = std::thread::Builder::new()
            .name("wathaeq-parts".into())
            .spawn(move || {
                let mut shown = 0.0;
                let told = weak.clone();
                let said = work(&job, &flight, &mut |so_far| {
                    if so_far - shown >= 0.01 {
                        shown = so_far;
                        let _ = told.upgrade_in_event_loop(move |win| {
                            win.global::<Splitting>().set_done(so_far);
                        });
                    }
                });
                if !said.made {
                    flight.failed();
                }
                drop(flight);
                let _ = weak.upgrade_in_event_loop(move |win| {
                    let ui = win.global::<Splitting>();
                    ui.invoke_ended(number, said.made);
                    ui.set_busy(false);
                    say(&win, said);
                    report_content(&win);
                });
            });
        if spawned.is_err() {
            ui.invoke_ended(number, false);
            ui.set_busy(false);
            say(
                &win,
                failed(
                    "The new files couldn't be made: the computer is too busy.",
                    "تعذّر إنشاء الملفات الجديدة لأن الجهاز مشغول.",
                ),
            );
        }
    }

    fn run(&self, act: impl FnOnce(&Self) -> Result<(), Option<Said>>) {
        if let (Err(Some(said)), Some(win)) = (act(self), self.weak.upgrade()) {
            say(&win, said);
        }
    }

    fn extract(&self, kind: Extraction) -> Result<(), Option<Said>> {
        let (path, doc, selected) = self.source()?;
        let typed = self.typed(|ui| ui.get_pages());
        let pages = if typed.trim().is_empty() {
            selected
        } else {
            parse_page_list_ordered(&typed, doc.page_count()).map_err(|_| Some(no_such(&doc)))?
        };
        if !matches!(kind, Extraction::Pages) {
            let pictures = matches!(kind, Extraction::Pictures);
            self.start(
                path,
                doc,
                move |job, _, _| {
                    job.content((!pages.is_empty()).then_some(pages.as_slice()), pictures)
                },
                [typed, String::new()],
            );
            return Ok(());
        }
        if pages.is_empty() {
            return Err(Some(failed(
                "Select the pages first, or write them here, such as 1-3, 5.",
                "حدد الصفحات أولًا، أو اكتبها هنا، مثل 1-3، 5.",
            )));
        }
        self.start(
            path,
            doc,
            move |job, _, _| job.extract(&pages),
            [typed, String::new()],
        );
        Ok(())
    }

    fn typed(&self, get: impl FnOnce(&Splitting) -> slint::SharedString) -> String {
        self.weak
            .upgrade()
            .map(|win| get(&win.global::<Splitting>()).into())
            .unwrap_or_default()
    }

    fn split(&self) -> Result<(), Option<Said>> {
        let (path, doc, _) = self.source()?;
        let way = self
            .weak
            .upgrade()
            .map_or(0, |win| win.global::<Splitting>().get_way());
        let by = match way {
            1 => SplitBy::Bookmarks,
            2 => match number(&self.typed(|ui| ui.get_size())) {
                Some(size) if (0.01..=100_000.0).contains(&size) => {
                    SplitBy::Size((size * MEGABYTE) as usize)
                }
                _ => {
                    return Err(Some(failed(
                        "Write the largest size as a number of megabytes, such as 10.",
                        "اكتب أكبر حجم بالميغابايت، مثل 10.",
                    )));
                }
            },
            3 => {
                let typed = self.typed(|ui| ui.get_lists());
                let lists: Vec<String> = typed
                    .split([';', '؛'])
                    .map(|list| list.trim().to_string())
                    .filter(|list| !list.is_empty())
                    .collect();
                if lists.is_empty() {
                    return Err(Some(failed(
                        "Write the pages of each file, such as 1-3; 4-9.",
                        "اكتب صفحات كل ملف، مثل 1-3؛ 4-9.",
                    )));
                }
                SplitBy::Lists(lists)
            }
            _ => match number(&self.typed(|ui| ui.get_every())) {
                Some(n) if n >= 1.0 && n.fract() == 0.0 => SplitBy::Pages(n as usize),
                _ => {
                    return Err(Some(failed(
                        "Write how many pages each file gets, such as 10.",
                        "اكتب عدد صفحات كل ملف، مثل 10.",
                    )));
                }
            },
        };
        let parts = match plan_parts(&doc, &by) {
            Ok(parts) => parts.map(|p| p.len()),
            Err(Error::BudgetExceeded(why)) => {
                return Err(Some(not_made(&Error::BudgetExceeded(why))));
            }
            Err(_) => return Err(Some(no_such(&doc))),
        };
        if parts == Some(1) && way != 3 {
            return Err(Some(if way == 1 {
                failed(
                    "The outline of this file has no titles on different pages to split at.",
                    "ليس في فهرس هذا الملف عناوين في صفحات مختلفة ليُقسم عندها.",
                )
            } else {
                failed(
                    "That would put every page in one file.",
                    "بهذا العدد تبقى كل الصفحات في ملف واحد.",
                )
            }));
        }
        let lists = match way {
            3 => self.typed(|ui| ui.get_lists()),
            _ => String::new(),
        };
        self.start(
            path,
            doc,
            move |job, flight, show| {
                flight.track(parts);
                job.split(&by, parts, |fraction| {
                    flight.written();
                    show(fraction)
                })
            },
            [String::new(), lists],
        );
        Ok(())
    }
}

fn no_such(doc: &Document) -> Said {
    let count = doc.page_count();
    failed(
        &format!("These aren't pages of this file. It has pages 1 to {count}."),
        &format!("هذه ليست من صفحات الملف. صفحاته من 1 إلى {count}."),
    )
}

impl TabSet {
    /// Let the window make new files out of pages, written by `writer`.
    pub fn set_parts_writer(self: &Rc<Self>, writer: Arc<dyn PartsWriter>) {
        let Some(win) = self.window() else { return };
        super::redact::set_writer(self, &win, Arc::clone(&writer));
        super::sanitize::bind(self, &win, Arc::clone(&writer));
        super::portable::set_writer(self, &win, Arc::clone(&writer));
        super::smaller::set_writer(self, &win, Arc::clone(&writer));
        let cutter = Rc::new(Cutter {
            tabs: Rc::downgrade(self),
            weak: win.as_weak(),
            writer,
            stop: RefCell::default(),
            job: Cell::new(0),
        });
        let ui = win.global::<Splitting>();
        ui.set_available(true);
        let c = Rc::clone(&cutter);
        ui.on_extract(move || c.run(|c| c.extract(Extraction::Pages)));
        let c = Rc::clone(&cutter);
        ui.on_save_content(move |pictures| {
            if let Some(win) = c.weak.upgrade() {
                let ui = win.global::<Splitting>();
                if ui.get_busy() {
                    return;
                }
                ui.set_result_text("".into());
                ui.set_saving_content(true);
                c.run(|c| {
                    c.extract(if pictures {
                        Extraction::Pictures
                    } else {
                        Extraction::Text
                    })
                });
                if !ui.get_busy() {
                    report_content(&win);
                }
            }
        });
        let c = Rc::clone(&cutter);
        ui.on_split(move || c.run(Cutter::split));
        let tabs = Rc::downgrade(self);
        ui.on_ended(move |job, made| {
            if let Some(tabs) = tabs.upgrade() {
                tabs.parts_ended(job, made);
            }
        });
        ui.on_cancel(move || cutter.stop.borrow().store(true, Ordering::Relaxed));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_read_in_both_kinds_of_digits() {
        assert_eq!(number(" 10 "), Some(10.0));
        assert_eq!(number("٢٫٥"), Some(2.5));
        assert_eq!(number("0,5"), Some(0.5));
        for wrong in ["", "-1", "inf", "NaN", "1e9", "ten", ".", "1,000"] {
            assert_eq!(number(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn titles_become_names_every_system_takes() {
        assert_eq!(part_name("report", None, 8, 2), "report-09.pdf");
        let name = |title: &str| part_name("report", Some(title), 0, 2);
        assert_eq!(name("Costs: 2026/27?"), "01-Costs- 2026-27-.pdf");
        assert_eq!(name("  الفصل \u{202B}الأول\n"), "01-الفصل الأول.pdf");
        assert_eq!(name("../.."), "01--.pdf");
        assert_eq!(name("..."), "report-01.pdf");
        for long in ["ط".repeat(900), "كلمة ".repeat(900), "😀".repeat(900)] {
            let name = name(&long);
            assert!(name.len() <= 180 && name.len() > 100, "{}", name.len());
        }
    }
}
