// SPDX-License-Identifier: MPL-2.0
//! Saving the files inside a PDF. The system asks where, and nothing is ever opened or run.

use super::parts::{done, failed, name_of, say, Said};
use super::{
    tabs::TabSet, Attached, AttachedAnswer, AttachmentEntry, ExportFlightGuard, ViewerWindow,
};
use maktab_kit::plural::ArabicForms;
use slint::{ComponentHandle, ModelRc, VecModel, Weak};
use std::cell::{Cell, RefCell};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use wathaeq_core::{AttachedFile, AttachedLook, Document, Error, Risk};

/// Files saved together may take this much of the disk.
const MOST_TOGETHER: usize = 1_000_000_000;
/// Files named in one question. The rest are counted.
const MOST_NAMED: usize = 8;

/// Called with what was chosen, or `None` when nothing was.
pub type Chosen = Box<dyn FnOnce(Option<PathBuf>)>;

/// Why an attached file was not written.
#[derive(Debug)]
pub enum NotStored {
    /// It would replace a file that is open here.
    InUse,
    /// Updates replace what is in the folder of the app.
    AppFolder,
    Io(ErrorKind),
}

impl From<std::io::Error> for NotStored {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.kind())
    }
}

/// Where attached files go. The two questions are asked on the thread of the window.
pub trait AttachedStore: Send + Sync {
    /// Let the system ask for a file, starting next to `source` with `name`.
    fn ask_file(&self, win: &ViewerWindow, source: &Path, name: &str, then: Chosen);
    /// Let the system ask for a folder.
    fn ask_folder(&self, win: &ViewerWindow, source: &Path, then: Chosen);
    /// Write the chosen file. `new` when no file was there when it was chosen, so nobody agreed
    /// to replace one. Returns whether the system will know that it came from elsewhere.
    fn store(
        &self,
        file: &Path,
        new: bool,
        in_use: &[PathBuf],
        bytes: &[u8],
    ) -> Result<bool, NotStored>;
    /// Write a file in the chosen folder under the first free name. Never replaces one.
    fn store_in(&self, folder: &Path, name: &str, bytes: &[u8]) -> Result<bool, NotStored>;
}

/// The files of the document, as the window lists them.
pub(crate) fn entries(doc: &Document) -> ModelRc<AttachmentEntry> {
    let files = doc.embedded_files();
    let entries: Vec<AttachmentEntry> = files
        .iter()
        .map(|f| AttachmentEntry {
            name: f.name.as_str().into(),
            page: f.page.map_or(0, |p| (p + 1) as i32),
            can_jump: f.page.is_some(),
            description: f
                .description
                .as_deref()
                .unwrap_or_default()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .into(),
            size: f.size_bytes.map_or(-1.0, |size| size as f32),
            warning: f.potentially_executable,
            here: f.is_here(),
        })
        .collect();
    Rc::new(VecModel::from(entries)).into()
}

/// What an attached file is, without its bytes.
struct Look {
    index: usize,
    name: String,
    risk: Option<Risk>,
    misleading: bool,
    other_content: bool,
}

impl From<AttachedLook> for Look {
    fn from(look: AttachedLook) -> Self {
        Self {
            index: look.index,
            name: look.name,
            risk: look.risk,
            misleading: look.misleading,
            other_content: look.other_content,
        }
    }
}

impl Look {
    fn at(index: usize, file: &AttachedFile) -> Self {
        Self {
            index,
            name: file.name.clone(),
            risk: file.risk,
            misleading: file.misleading,
            other_content: file.other_content,
        }
    }

    fn asks(&self) -> bool {
        self.risk.is_some() || self.misleading || self.other_content
    }

    fn kind(&self, rtl: bool) -> String {
        let (en, ar) = match self.risk {
            Some(Risk::Program) => ("a program", "برنامج"),
            Some(Risk::Script) => (
                "a script, which runs commands",
                "ملف أوامر ينفّذ تعليمات على الجهاز",
            ),
            Some(Risk::Installer) => ("an installer", "ملف تثبيت"),
            Some(Risk::Shortcut) => (
                "a shortcut, which can start programs",
                "اختصار يمكن أن يشغّل برامج",
            ),
            Some(Risk::Macros) => (
                "an Office file with macros, which can run commands",
                "ملف Office فيه وحدات ماكرو يمكن أن تنفّذ أوامر",
            ),
            Some(Risk::DiskImage) => (
                "a disk image, which can hold programs",
                "صورة قرص قد تحتوي على برامج",
            ),
            Some(Risk::Settings) => (
                "a file that changes the settings of the system",
                "ملف يغيّر إعدادات النظام",
            ),
            Some(Risk::WebPage) => (
                "a web page, which can run scripts",
                "صفحة ويب يمكن أن تنفّذ أوامر",
            ),
            None => {
                return match self.name.rsplit_once('.') {
                    Some((_, end)) if self.other_content && rtl => {
                        format!("ليس ملف \u{2066}.{end}\u{2069} في الحقيقة")
                    }
                    Some((_, end)) if self.other_content => format!("not really a .{end} file"),
                    Some((_, end)) if rtl => format!("ملف من نوع \u{2066}.{end}\u{2069}"),
                    Some((_, end)) => format!("a .{end} file"),
                    None if rtl => "ملف بلا نوع".into(),
                    None => "a file without a type".into(),
                }
            }
        };
        if rtl { ar } else { en }.into()
    }

    fn question(&self, rtl: bool) -> String {
        let kind = self.kind(rtl);
        match (self.misleading && !self.other_content, rtl) {
            (true, false) => format!(
                "The name looks like another kind of file, but this is {kind}. Save it only if you trust where this PDF came from."
            ),
            (false, false) => {
                format!("This is {kind}. Save it only if you trust where this PDF came from.")
            }
            (true, true) => format!(
                "يوحي الاسم بنوع آخر، لكن هذا الملف {kind}. لا تحفظه إلا إذا كنت تثق بمصدر ملف PDF هذا."
            ),
            (false, true) => format!(
                "هذا الملف {kind}. لا تحفظه إلا إذا كنت تثق بمصدر ملف PDF هذا."
            ),
        }
    }
}

/// One line for each file that needs a question.
fn list(looks: &[Look], rtl: bool) -> String {
    let asked: Vec<&Look> = looks.iter().filter(|look| look.asks()).collect();
    let mut lines: Vec<String> = asked
        .iter()
        .take(MOST_NAMED)
        .map(|look| {
            let colon = if rtl { "،" } else { "," };
            format!("\u{2068}{}\u{2069}{colon} {}", look.name, look.kind(rtl))
        })
        .collect();
    let more = asked.len().saturating_sub(MOST_NAMED);
    if more > 0 {
        lines.push(if rtl {
            ArabicForms {
                zero: "",
                one: "وملف آخر",
                two: "وملفان آخران",
                few: "و{n} ملفات أخرى",
                many: "و{n} ملفًا آخر",
                other: "و{n} ملف آخر",
            }
            .format(more as u64)
        } else {
            format!("and {more} more")
        });
    }
    lines.push(
        if rtl {
            "لا تحفظها إلا إذا كنت تثق بمصدر ملف PDF هذا."
        } else {
            "Save them only if you trust where this PDF came from."
        }
        .into(),
    );
    lines.join("\n")
}

fn files(n: usize) -> (String, String) {
    let en = if n == 1 {
        "1 file".into()
    } else {
        format!("{n} files")
    };
    let ar = ArabicForms {
        zero: "لم يُحفظ أي ملف",
        one: "حُفظ ملف واحد",
        two: "حُفظ ملفان",
        few: "حُفظت {n} ملفات",
        many: "حُفظ {n} ملفًا",
        other: "حُفظ {n} ملف",
    };
    (en, ar.format(n as u64))
}

fn nothing_saved() -> Said {
    done(
        "Stopped. Nothing was saved.".into(),
        "أُوقف العمل، ولم يُحفظ شيء.".into(),
    )
}

fn not_read(name: &str, err: &Error) -> Said {
    failed(
        &format!("\u{2068}{name}\u{2069} couldn't be read from this PDF ({err})."),
        &format!("تعذّرت قراءة \u{2068}{name}\u{2069} من ملف PDF هذا."),
    )
}

fn not_stored(why: &NotStored) -> Said {
    match why {
        NotStored::InUse => failed(
            "That file is open in Wathaeq. Choose another name.",
            "هذا الملف مفتوح في وثائق. اختر اسمًا آخر.",
        ),
        NotStored::AppFolder => failed(
            "Updates replace what is in the folder of Wathaeq. Choose another folder.",
            "التحديثات تستبدل ما في مجلد وثائق. اختر مجلدًا آخر.",
        ),
        NotStored::Io(kind) => failed(
            &format!("The file couldn't be saved ({kind:?})."),
            &format!("تعذّر حفظ الملف ({kind:?})."),
        ),
    }
}

/// What the person should know about files that were saved.
#[derive(Default)]
struct Notes {
    unmarked: bool,
    damaged: Vec<String>,
}

impl Notes {
    fn add(&self, en: &mut String, ar: &mut String) {
        if !self.damaged.is_empty() {
            let names = |comma: &str| {
                let names = self.damaged.iter().take(MOST_NAMED);
                let names: Vec<String> = names.map(|n| format!("\u{2068}{n}\u{2069}")).collect();
                names.join(comma)
            };
            *en += &format!(
                " It may be incomplete or damaged in this PDF: {}.",
                names(", ")
            );
            *ar += &format!(" قد يكون ناقصًا أو تالفًا في ملف PDF هذا: {}.", names("، "));
        }
        if self.unmarked {
            *en += " This drive can't note that it came from a PDF, so the system won't warn you when you open it.";
            *ar += " لا يستطيع هذا القرص تسجيل أن مصدره ملف PDF، لذلك لن يحذّرك النظام عند فتحه.";
        }
    }
}

/// The document whose files are saved.
#[derive(Clone)]
struct Origin {
    doc: Arc<Document>,
    source: PathBuf,
}

/// What the work beside the window came to.
enum Ready {
    One(Origin, usize, AttachedFile),
    All(Origin, Vec<Look>),
    Said(Said),
}

/// What is saved after the question.
enum Waiting {
    One(Origin, AttachedFile),
    Renamed(AttachedFile, PathBuf, bool),
    All(Origin, Vec<Look>),
}

fn save_one(
    store: &dyn AttachedStore,
    file: &AttachedFile,
    to: &Path,
    new: bool,
    in_use: &[PathBuf],
) -> Said {
    match store.store(to, new, in_use, &file.bytes) {
        Ok(marked) => {
            let name = name_of(to);
            let mut en = format!("Saved {name}.");
            let mut ar = format!("حُفظ الملف {name}.");
            let notes = Notes {
                unmarked: !marked,
                damaged: file
                    .damaged
                    .then(|| file.name.clone())
                    .into_iter()
                    .collect(),
            };
            notes.add(&mut en, &mut ar);
            done(en, ar)
        }
        Err(why) => not_stored(&why),
    }
}

/// Why not every file was saved.
enum Ended {
    Stopped,
    Full,
}

fn save_many(
    store: &dyn AttachedStore,
    from: &Origin,
    looks: &[Look],
    folder: &Path,
    stop: &AtomicBool,
) -> Said {
    let mut notes = Notes::default();
    let mut missed = Vec::new();
    let mut saved = 0;
    let mut ended = None;
    for look in looks {
        let read = from.doc.attached_file(look.index, stop);
        if stop.load(Ordering::Relaxed) {
            ended = Some(Ended::Stopped);
            break;
        }
        let stored = read.map_err(|_| NotStored::Io(ErrorKind::InvalidData));
        match stored.and_then(|file| {
            let marked = store.store_in(folder, &look.name, &file.bytes)?;
            Ok((marked, file.damaged))
        }) {
            Ok((marked, damaged)) => {
                saved += 1;
                notes.unmarked |= !marked;
                if damaged {
                    notes.damaged.push(look.name.clone());
                }
            }
            Err(why @ NotStored::AppFolder) => return not_stored(&why),
            Err(NotStored::Io(ErrorKind::StorageFull | ErrorKind::QuotaExceeded)) => {
                ended = Some(Ended::Full);
                break;
            }
            Err(why) => missed.push(match why {
                NotStored::Io(kind) => format!("\u{2068}{}\u{2069} ({kind:?})", look.name),
                _ => format!("\u{2068}{}\u{2069}", look.name),
            }),
        }
    }
    let (count, ar) = files(saved);
    let mut en = format!("Saved {count} in {}.", name_of(folder));
    let mut ar = format!("{ar} في {}.", name_of(folder));
    match ended {
        Some(Ended::Stopped) => {
            en = format!("Stopped. {en}");
            ar = format!("أُوقف العمل. {ar}");
        }
        Some(Ended::Full) => {
            en += " The drive is full, so the rest were not saved.";
            ar += " القرص ممتلئ، فلم يُحفظ الباقي.";
        }
        None => {}
    }
    notes.add(&mut en, &mut ar);
    if missed.is_empty() {
        return match ended {
            Some(Ended::Full) => failed(&en, &ar),
            _ => done(en, ar),
        };
    }
    let more = missed.len().saturating_sub(MOST_NAMED);
    missed.truncate(MOST_NAMED);
    en += &format!(" Not saved: {}", missed.join(", "));
    ar += &format!(" لم يُحفظ: {}", missed.join("، "));
    if more > 0 {
        en += &format!(", and {more} more");
        ar += &format!("، وغيرها ({more})");
    }
    failed(&(en + "."), &(ar + "."))
}

struct Saver {
    tabs: std::rc::Weak<TabSet>,
    weak: Weak<ViewerWindow>,
    store: Arc<dyn AttachedStore>,
    send: Sender<Ready>,
    receive: Receiver<Ready>,
    waiting: RefCell<Option<Waiting>>,
    /// The system asks where to save something.
    choosing: Cell<bool>,
    stop: RefCell<Arc<AtomicBool>>,
}

impl Saver {
    fn busy(&self, on: bool) {
        if let Some(win) = self.weak.upgrade() {
            let ui = win.global::<Attached>();
            ui.set_busy(on);
            ui.set_can_stop(false);
        }
    }

    /// Work on many files that the window can stop.
    fn start_many(&self, work: impl FnOnce(&AtomicBool) -> Ready + Send + 'static) {
        self.start(work);
        if let Some(win) = self.weak.upgrade() {
            let ui = win.global::<Attached>();
            ui.set_can_stop(ui.get_busy());
        }
    }

    fn say(&self, said: Said) {
        if let Some(win) = self.weak.upgrade() {
            say(&win, said);
        }
    }

    /// The document that is showing, when nothing else is going on.
    fn from(&self) -> Option<Origin> {
        let win = self.weak.upgrade()?;
        let ui = win.global::<Attached>();
        if ui.get_busy() || !ui.get_title().is_empty() {
            return None;
        }
        let (source, state) = self.tabs.upgrade()?.showing()?;
        let doc = Arc::clone(state.borrow().document());
        Some(Origin { doc, source })
    }

    /// Do `work` beside the window, which stays usable.
    fn start(&self, work: impl FnOnce(&AtomicBool) -> Ready + Send + 'static) {
        let (Some(win), Some(tabs)) = (self.weak.upgrade(), self.tabs.upgrade()) else {
            return;
        };
        self.busy(true);
        win.set_error_text("".into());
        win.set_status("".into());
        // An update waits until the files are written.
        let stop = Arc::<AtomicBool>::default();
        self.stop.replace(Arc::clone(&stop));
        let flight = ExportFlightGuard::enter(tabs.exports(), &stop);
        let (weak, send) = (self.weak.clone(), self.send.clone());
        let spawned = std::thread::Builder::new()
            .name("wathaeq-attached".into())
            .spawn(move || {
                // Whatever happens, the window must not wait for ever.
                let work = std::panic::AssertUnwindSafe(|| work(&stop));
                let ready = std::panic::catch_unwind(work).unwrap_or_else(|_| {
                    Ready::Said(failed(
                        "The attached file couldn't be read.",
                        "تعذّرت قراءة الملف المرفق.",
                    ))
                });
                drop(flight);
                let _ = send.send(ready);
                let _ = weak.upgrade_in_event_loop(|win| win.global::<Attached>().invoke_ready());
            });
        if spawned.is_err() {
            self.busy(false);
            self.say(failed(
                "The file couldn't be saved: the computer is too busy.",
                "تعذّر حفظ الملف لأن الجهاز مشغول.",
            ));
        }
    }

    fn save(&self, index: usize) {
        let Some(from) = self.from() else { return };
        self.start(move |stop| match from.doc.attached_file(index, stop) {
            Ok(file) => Ready::One(from, index, file),
            Err(err) => {
                let file = from.doc.embedded_files().get(index);
                Ready::Said(not_read(file.map_or("", |f| f.name.as_str()), &err))
            }
        });
    }

    fn save_all(&self) {
        let Some(from) = self.from() else { return };
        self.start_many(move |stop| {
            match from.doc.look_at_attached(MOST_TOGETHER, stop) {
                Ok(looks) => Ready::All(from, looks.into_iter().map(Look::from).collect()),
                Err(Error::Cancelled) => Ready::Said(nothing_saved()),
                Err(_) => Ready::Said(failed(
                    "These files take more than 1 GB together, so nothing was saved. You can save them one by one.",
                    "حجم هذه الملفات معًا أكثر من 1 غيغابايت، فلم يُحفظ شيء. يمكنك حفظها واحدًا واحدًا.",
                )),
            }
        });
    }

    fn ready(self: &Rc<Self>) {
        // The question about closing comes first. The window calls again when it is over.
        if self
            .weak
            .upgrade()
            .is_none_or(|win| crate::close::holds(&win))
        {
            return;
        }
        while let Ok(ready) = self.receive.try_recv() {
            self.busy(false);
            // An update that is being installed closes the window.
            if !matches!(ready, Ready::Said(_)) && self.in_use().is_none() {
                continue;
            }
            match ready {
                Ready::Said(said) => self.say(said),
                Ready::One(from, index, file) => {
                    let look = Look::at(index, &file);
                    let asks = look.asks();
                    let waiting = Waiting::One(from, file);
                    if asks {
                        self.ask(std::slice::from_ref(&look), false, waiting);
                    } else {
                        self.choose(waiting);
                    }
                }
                Ready::All(from, looks) if looks.is_empty() => {
                    drop(from);
                    self.say(failed(
                        "None of these files is inside this PDF.",
                        "ليس أي من هذه الملفات داخل ملف PDF هذا.",
                    ));
                }
                Ready::All(from, looks) if looks.iter().any(Look::asks) => {
                    let others = looks.iter().any(|look| !look.asks());
                    if let Some(win) = self.weak.upgrade() {
                        win.global::<Attached>().set_has_others(others);
                    }
                    // Shown from a list of its own, because the files wait with the question.
                    let shown: Vec<Look> = looks
                        .iter()
                        .filter(|look| look.asks())
                        .map(|look| Look {
                            index: look.index,
                            name: look.name.clone(),
                            risk: look.risk,
                            misleading: look.misleading,
                            other_content: look.other_content,
                        })
                        .collect();
                    self.ask(&shown, true, Waiting::All(from, looks));
                }
                Ready::All(from, looks) => self.choose(Waiting::All(from, looks)),
            }
        }
    }

    fn ask(&self, looks: &[Look], many: bool, waiting: Waiting) {
        let Some(win) = self.weak.upgrade() else {
            return;
        };
        let rtl = win.get_rtl();
        let (title, text) = match (many, rtl, looks) {
            (false, _, [look, ..]) => {
                (format!("\u{2068}{}\u{2069}", look.name), look.question(rtl))
            }
            (_, false, _) => (
                "Check these files before you save them".into(),
                list(looks, rtl),
            ),
            (_, true, _) => ("تحقّق من هذه الملفات قبل حفظها".into(), list(looks, rtl)),
        };
        self.waiting.replace(Some(waiting));
        let ui = win.global::<Attached>();
        ui.set_of_many(many);
        ui.set_text(text.into());
        ui.set_title(title.into());
    }

    fn answer(self: &Rc<Self>, answer: AttachedAnswer) {
        if let Some(win) = self.weak.upgrade() {
            win.global::<Attached>().set_title("".into());
        }
        let Some(waiting) = self.waiting.take() else {
            return;
        };
        match (answer, waiting) {
            (AttachedAnswer::Cancel, _) => {}
            (_, Waiting::Renamed(file, to, new)) => self.write_one(file, to, new),
            (AttachedAnswer::Others, Waiting::All(from, mut looks)) => {
                looks.retain(|look| !look.asks());
                self.choose(Waiting::All(from, looks));
            }
            (_, waiting) => self.choose(waiting),
        }
    }

    fn write_one(&self, file: AttachedFile, to: PathBuf, new: bool) {
        let Some(in_use) = self.in_use() else { return };
        let store = Arc::clone(&self.store);
        self.start(move |stop| {
            if stop.load(Ordering::Relaxed) {
                return Ready::Said(nothing_saved());
            }
            Ready::Said(save_one(store.as_ref(), &file, &to, new, &in_use))
        });
    }

    /// Let the system ask where, and save there.
    fn choose(self: &Rc<Self>, waiting: Waiting) {
        let Some(win) = self.weak.upgrade() else {
            return;
        };
        if self.choosing.replace(true) {
            return;
        }
        // Nothing else is saved while the window of the system is open.
        self.busy(true);
        let saver = Rc::clone(self);
        let came = move |chosen: Option<PathBuf>| {
            saver.choosing.set(false);
            saver.busy(false);
            Some((saver, chosen?))
        };
        match waiting {
            Waiting::Renamed(..) => unreachable!("a destination was already chosen"),
            Waiting::One(from, file) => {
                let name = file.name.clone();
                let then = move |chosen: Option<PathBuf>| {
                    let Some((saver, to)) = came(chosen) else {
                        return;
                    };
                    // Without an answer nothing is replaced.
                    let there = crate::drives::answers(&to, crate::drives::PATIENT);
                    let new = !there || to.symlink_metadata().is_err();
                    if to.file_name().and_then(|n| n.to_str()).is_some_and(|name| {
                        name != file.name && wathaeq_core::attachment_warning(name)
                    }) {
                        if let Some(win) = saver.weak.upgrade() {
                            let ui = win.global::<Attached>();
                            saver.waiting.replace(Some(Waiting::Renamed(file, to, new)));
                            ui.set_of_many(false);
                            ui.set_text(if win.get_rtl() { "قد يشغّل الاسم الجديد برامج أو أوامر عند فتح الملف. لا تحفظه إلا إذا كنت تثق بمصدره." } else { "With the new name this file may run programs or commands when opened. Save only if you trust its source." }.into());
                            ui.set_title(
                                if win.get_rtl() {
                                    "تحذير أمني"
                                } else {
                                    "Security warning"
                                }
                                .into(),
                            );
                        }
                        return;
                    }
                    saver.write_one(file, to, new);
                };
                self.store
                    .ask_file(&win, &from.source, &name, Box::new(then));
            }
            Waiting::All(from, looks) => {
                let source = from.source.clone();
                let then = move |chosen: Option<PathBuf>| {
                    let Some((saver, folder)) = came(chosen) else {
                        return;
                    };
                    if saver.in_use().is_none() {
                        return;
                    }
                    let store = Arc::clone(&saver.store);
                    saver.start_many(move |stop| {
                        Ready::Said(save_many(store.as_ref(), &from, &looks, &folder, stop))
                    });
                };
                self.store.ask_folder(&win, &source, Box::new(then));
            }
        }
    }

    /// The files that are open, which no other may replace. `None` when an update is being
    /// installed by now, which is said.
    fn in_use(&self) -> Option<Vec<PathBuf>> {
        let tabs = self.tabs.upgrade()?;
        if tabs.installing() {
            self.say(failed(
                "Nothing was saved, because an update is being installed.",
                "لم يُحفظ شيء لأن تحديثًا يُثبَّت الآن.",
            ));
            return None;
        }
        Some(tabs.open_paths())
    }
}

impl TabSet {
    /// Let the window save the files inside a PDF through `store`.
    pub fn set_attached_store(self: &Rc<Self>, store: Arc<dyn AttachedStore>) {
        let Some(win) = self.window() else { return };
        let (send, receive) = channel();
        let saver = Rc::new(Saver {
            tabs: Rc::downgrade(self),
            weak: win.as_weak(),
            store,
            send,
            receive,
            waiting: RefCell::default(),
            choosing: Cell::new(false),
            stop: RefCell::default(),
        });
        let ui = win.global::<Attached>();
        ui.set_available(true);
        let s = Rc::clone(&saver);
        ui.on_save(move |index| {
            if let Ok(index) = usize::try_from(index) {
                s.save(index);
            }
        });
        let s = Rc::clone(&saver);
        ui.on_save_all(move || s.save_all());
        let s = Rc::clone(&saver);
        ui.on_stop(move || s.stop.borrow().store(true, Ordering::Relaxed));
        let s = Rc::clone(&saver);
        ui.on_answer(move |answer| s.answer(answer));
        ui.on_ready(move || saver.ready());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn look(name: &str, risk: Option<Risk>, misleading: bool) -> Look {
        Look {
            index: 0,
            name: name.into(),
            risk,
            misleading,
            other_content: false,
        }
    }

    #[test]
    fn a_question_names_what_the_file_is() {
        let program = look("a.pdf.exe", Some(Risk::Program), true);
        assert!(program.question(false).contains("but this is a program."));
        assert!(program.question(true).contains("لكن هذا الملف برنامج."));
        let macros = look("a.docm", Some(Risk::Macros), false);
        assert!(macros
            .question(false)
            .starts_with("This is an Office file with macros"));
        let text = look("a.pdf.txt", None, true);
        assert!(text.question(false).contains("this is a .txt file"));
        let mut other = look("a.docx.pdf", None, false);
        assert!(!other.asks());
        other.other_content = true;
        assert!(other.asks());
        assert!(other
            .question(false)
            .starts_with("This is not really a .pdf file."));
    }

    #[test]
    fn a_long_list_is_counted() {
        let mut looks: Vec<Look> = (0..12)
            .map(|i| look(&format!("{i}.exe"), Some(Risk::Program), false))
            .collect();
        looks.push(look("a.csv", None, false));
        let text = list(&looks, false);
        assert!(
            text.contains("\u{2068}7.exe\u{2069}, a program\nand 4 more\n"),
            "{text}"
        );
        assert!(!text.contains("a.csv") && !text.contains("8.exe"));
        assert!(list(&looks, true).contains("و4 ملفات أخرى"));
    }
}
