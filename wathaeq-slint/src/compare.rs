// SPDX-License-Identifier: MPL-2.0
//! Two files side by side: reads and compares them in the background, draws their pages, and says
//! where each change is.

use super::{
    paper, read_bounded_local_file, selection::on_paper, CompareBox, CompareFile, ComparePlace,
    CompareRow, CompareSheet, Comparing, LruCache, Pixels, RenderKey, ViewerWindow,
};
use slint::{ComponentHandle, Image, VecModel, Weak};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, Sender},
    Arc,
};
use wathaeq_core::compare::{pair_by_look, Part};
use wathaeq_core::text::SourcePaint;
use wathaeq_core::{
    Change, Comparer, Comparison, Document, Error, Limits, PageText, PaintShape, Rect,
};
use wathaeq_render::looks::{differences, same, Difference, Look, Place, Sheet, FINE, QUICK};
use wathaeq_render::{render_checked_with_cache, RenderCache, RenderOptions};

/// The drawn pages of one file.
const CACHE: usize = 64 * 1024 * 1024;
/// A page is not drawn with more pixels than this.
const MOST_PIXELS: f32 = 8_000_000.0;
/// More pages than this don't wait to be drawn. Those asked for last come first.
const WAITING: usize = 16;
/// How much of the work is reading the text. The rest is comparing pictures.
const READING: f32 = 0.4;
/// What was drawn of so many pages is kept for the next ones.
const TOGETHER: usize = 16;
/// Drawings that are this close to each other are at the same place, in points.
const NEAR: f32 = 0.5;
/// The same for letters.
const NEAR_LETTER: f32 = 0.1;
/// This close to a letter, a difference can be a part of the letter.
const BESIDE: f32 = 4.0;

/// The file chosen to compare with is 0, the one that was showing is 1.
type Pair<T> = [T; 2];

enum Answer {
    /// It needs a password, or another one.
    Locked {
        bytes: Vec<u8>,
        wrong: bool,
    },
    /// The other file can't be opened.
    Failed,
    /// Both are open, but comparing them went wrong.
    Broken,
    Progress(f32),
    Done(Box<Found>),
    Drawn(usize, RenderKey, Option<Pixels>),
}

struct Found {
    docs: Pair<Arc<Document>>,
    changes: Vec<Change>,
    /// Pages with scans or pictures that were compared by their look.
    pictures: usize,
    /// Pages that are scans or pictures, and are not the same in every dot. What is different on
    /// them is not known.
    scans: usize,
    /// Pages with a difference that is not certain enough to be listed.
    unsure: usize,
    /// Pages whose pictures and drawings were not compared, because the same words and the drawings
    /// are at other places, or because they have no page to compare with.
    uncompared: usize,
    /// On some pages the same words are at other places, or belong to no page of the other file.
    /// How they look was not compared.
    moved: bool,
    /// Some pages have another page number, which is not in `changes`.
    renumbered: bool,
    /// Something could not be read or drawn.
    incomplete: bool,
}

struct File {
    name: String,
    doc: Arc<Document>,
    /// The heights of the pages before each page, and of all.
    above: Vec<f32>,
    cache: LruCache,
}

/// Sends answers of a background thread to the window.
#[derive(Clone)]
struct Post {
    weak: Weak<ViewerWindow>,
    to: Sender<Answer>,
}

impl Post {
    fn send(&self, answer: Answer) {
        if self.to.send(answer).is_err() {
            return;
        }
        let weak = self.weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(win) = weak.upgrade() {
                win.global::<Comparing>().invoke_drain();
            }
        });
    }
}

struct Work {
    cancel: Arc<AtomicBool>,
    post: Post,
    answers: Receiver<Answer>,
    names: Pair<String>,
    showing: Arc<Document>,
    /// The other file, while it waits for its password.
    locked: Option<Vec<u8>>,
    files: Option<Pair<File>>,
    changes: Vec<Change>,
    /// Which changes are on a page of a file.
    on_page: HashMap<(usize, usize), Vec<usize>>,
    /// The file that was showing is the old one.
    swapped: bool,
    drawing: HashSet<(usize, RenderKey)>,
    painter: Option<Sender<(usize, RenderKey)>>,
}

impl Drop for Work {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

fn part(change: &Change, file: usize) -> &Part {
    if file == 0 {
        &change.old
    } else {
        &change.new
    }
}

impl Work {
    /// The file on a side of the window.
    fn file(&self, side: i32) -> usize {
        usize::from((side != 0) != self.swapped)
    }

    /// Bring the changes in the order of the new file.
    fn sort(&mut self) {
        let new = self.file(1);
        self.changes.sort_by_key(|c| {
            let p = part(c, new);
            (p.page, p.byte)
        });
        self.on_page.clear();
        for (row, change) in self.changes.iter().enumerate() {
            for file in [0, 1] {
                let p = part(change, file);
                let areas = p.areas.iter().map(|a| a.0);
                for page in p.spots.iter().map(|s| s.page).chain(areas) {
                    let rows = self.on_page.entry((file, page)).or_default();
                    if rows.last() != Some(&row) {
                        rows.push(row);
                    }
                }
            }
        }
    }

    fn row(&self, change: &Change) -> CompareRow {
        let (old, new) = (part(change, self.file(0)), part(change, self.file(1)));
        let has = |p: &Part| !p.spots.is_empty() || !p.areas.is_empty();
        let pages = |p: &Part| {
            let areas = p.areas.iter().map(|a| a.0);
            let all: HashSet<usize> = p.spots.iter().map(|s| s.page).chain(areas).collect();
            all.len()
        };
        CompareRow {
            kind: match (has(old), has(new)) {
                (false, true) => 0,
                (true, false) => 1,
                _ => 2,
            },
            picture: change.picture,
            old: old.text.as_str().into(),
            new: new.text.as_str().into(),
            old_page: old.page as i32 + 1,
            new_page: new.page as i32 + 1,
            pages: pages(old).max(pages(new)) as i32,
        }
    }

    fn boxes(&self, side: i32, page: usize) -> Vec<CompareBox> {
        let file = self.file(side);
        let Some(files) = &self.files else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for &row in self.on_page.get(&(file, page)).into_iter().flatten() {
            for r in rects(&files[file].doc, part(&self.changes[row], file), page) {
                out.push(CompareBox {
                    x: r.x,
                    y: r.y,
                    w: r.w,
                    h: r.h,
                    row: row as i32,
                });
            }
        }
        out
    }

    fn place(&self, side: i32, row: usize) -> ComparePlace {
        let file = self.file(side);
        let (Some(files), Some(change)) = (&self.files, self.changes.get(row)) else {
            return ComparePlace::default();
        };
        let p = part(change, file);
        let doc = &files[file].doc;
        let tops = rects(doc, p, p.page).into_iter().map(|r| r.y);
        let y = tops.reduce(f32::min).or_else(|| {
            // Nothing is here in this file. Show the words beside it.
            let glyphs = &guarded(|| doc.page_text(p.page))?.ok()?.glyphs;
            let at = glyphs.partition_point(|g| g.byte_end < p.byte);
            Some(glyphs.get(at).or(glyphs.last())?.rect.y)
        });
        ComparePlace {
            page: p.page as i32,
            y: y.unwrap_or(0.0),
        }
    }

    fn raster(&mut self, side: i32, page: usize, scale: f32, invert: bool, paper: i32) -> Image {
        let file = self.file(side);
        let Some(files) = &mut self.files else {
            return Image::default();
        };
        let this = &mut files[file];
        let Ok(info) = this.doc.page_info(page) else {
            return Image::default();
        };
        let most = (MOST_PIXELS / (info.width * info.height).max(1.0)).sqrt();
        let options = RenderOptions {
            invert_paper: invert,
            ..RenderOptions::default()
        };
        let mut key = RenderKey::new(page, scale.min(most), false, options);
        key.paper = paper;
        if let Some((pixels, _)) = this.cache.get(key) {
            return Image::from_rgba8(pixels);
        }
        if self.drawing.insert((file, key)) {
            if let Some(painter) = &self.painter {
                let _ = painter.send((file, key));
            }
        }
        // Another size of it is better than nothing until then.
        let other = this.cache.entries.iter().rev();
        other
            .filter(|e| e.key.page == page && e.key.invert_paper == invert && e.key.paper == paper)
            .map(|e| Image::from_rgba8(e.pixels.clone()))
            .next()
            .unwrap_or_default()
    }
}

/// Where a part of a change is on a page.
fn rects(doc: &Document, part: &Part, page: usize) -> Vec<Rect> {
    let areas = part.areas.iter().filter(|a| a.0 == page).map(|a| a.1);
    let mut out: Vec<Rect> = areas.collect();
    let mut spots = part.spots.iter().filter(|s| s.page == page).peekable();
    if spots.peek().is_some() {
        if let Some(Ok(text)) = guarded(|| doc.page_text(page)) {
            out.extend(spots.flat_map(|s| text.selection_rects(s.range.clone())));
        }
    }
    out
}

/// Compares the file of a window with another one.
pub(crate) struct Desk {
    limits: Limits,
    work: RefCell<Option<Work>>,
}

impl Desk {
    pub(crate) fn bind(win: &ViewerWindow, limits: Limits) -> Rc<Self> {
        let desk = Rc::new(Self {
            limits,
            work: RefCell::default(),
        });
        let ui = win.global::<Comparing>();
        let (d, weak) = (Rc::clone(&desk), win.as_weak());
        ui.on_close(move || {
            d.work.take();
            if let Some(win) = weak.upgrade() {
                reset(&win, false);
            }
        });
        let (d, weak) = (Rc::clone(&desk), win.as_weak());
        ui.on_drain(move || {
            if let Some(win) = weak.upgrade() {
                d.drain(&win);
            }
        });
        let (d, weak) = (Rc::clone(&desk), win.as_weak());
        ui.on_unlock(move |password| {
            if let Some(win) = weak.upgrade() {
                d.unlock(&win, password.to_string());
            }
        });
        let (d, weak) = (Rc::clone(&desk), win.as_weak());
        ui.on_swap(move || {
            if let Some(win) = weak.upgrade() {
                if let Some(work) = d.work.borrow_mut().as_mut() {
                    work.swapped = !work.swapped;
                    work.sort();
                }
                d.show(&win);
            }
        });
        let d = Rc::clone(&desk);
        ui.on_raster(move |side, page, scale, invert, paper, _| {
            let Ok(mut work) = d.work.try_borrow_mut() else {
                return Image::default();
            };
            work.as_mut().map_or_else(Image::default, |w| {
                w.raster(side, page.max(0) as usize, scale, invert, paper)
            })
        });
        let d = Rc::clone(&desk);
        ui.on_boxes(move |side, page, _| {
            let work = d.work.borrow();
            let boxes = work.as_ref().map(|w| w.boxes(side, page.max(0) as usize));
            Rc::new(VecModel::from(boxes.unwrap_or_default())).into()
        });
        let d = Rc::clone(&desk);
        ui.on_place(move |side, row| {
            let work = d.work.borrow();
            let place = work.as_ref().map(|w| w.place(side, row.max(0) as usize));
            place.unwrap_or_default()
        });
        let d = Rc::clone(&desk);
        ui.on_above(move |side, page| {
            let work = d.work.borrow();
            let files = work.as_ref().and_then(|w| Some((w, w.files.as_ref()?)));
            files.map_or(0.0, |(w, files)| {
                let above = &files[w.file(side)].above;
                let page = (page.max(0) as usize).min(above.len() - 1);
                above[page]
            })
        });
        desk
    }

    /// Compare `showing` with the file at `path`, or with `live` when that is open here already.
    pub(crate) fn start(
        &self,
        win: &ViewerWindow,
        showing: (String, Arc<Document>),
        name: String,
        path: PathBuf,
        live: Option<Arc<Document>>,
    ) {
        let (to, answers) = mpsc::channel();
        let work = Work {
            cancel: Arc::new(AtomicBool::new(false)),
            post: Post {
                weak: win.as_weak(),
                to,
            },
            answers,
            names: [name, showing.0],
            showing: showing.1,
            locked: None,
            files: None,
            changes: Vec::new(),
            on_page: HashMap::new(),
            swapped: false,
            drawing: HashSet::new(),
            painter: None,
        };
        let limits = self.limits;
        run(&work, move || match live {
            Some(doc) => Ok(doc),
            None => {
                let bytes = read_bounded_local_file(&path, limits).map_err(|_| Answer::Failed)?;
                open(bytes, None, limits)
            }
        });
        *self.work.borrow_mut() = Some(work);
        reset(win, true);
    }

    fn unlock(&self, win: &ViewerWindow, password: String) {
        let limits = self.limits;
        if let Some(work) = self.work.borrow_mut().as_mut() {
            let Some(bytes) = work.locked.take() else {
                return;
            };
            run(work, move || open(bytes, Some(&password), limits));
        }
        reset(win, true);
    }

    fn drain(&self, win: &ViewerWindow) {
        let ui = win.global::<Comparing>();
        let mut done = false;
        {
            let mut work = self.work.borrow_mut();
            let Some(work) = work.as_mut() else { return };
            while let Ok(answer) = work.answers.try_recv() {
                match answer {
                    Answer::Progress(part) => ui.set_progress(part),
                    Answer::Locked { bytes, wrong } => {
                        work.locked = Some(bytes);
                        ui.set_busy(false);
                        ui.set_wrong(wrong);
                        ui.set_locked(true);
                    }
                    Answer::Failed | Answer::Broken => {
                        ui.set_busy(false);
                        ui.set_problem(
                            match (answer, win.get_rtl()) {
                                (Answer::Failed, true) => "تعذّر فتح الملف الآخر.",
                                (Answer::Failed, false) => "The other file can't be opened.",
                                (_, true) => "تعذّرت مقارنة هذين الملفين.",
                                (_, false) => "These two files can't be compared.",
                            }
                            .into(),
                        );
                    }
                    Answer::Done(found) => {
                        ui.set_pictures(found.pictures as i32);
                        ui.set_scans(found.scans as i32);
                        ui.set_unsure(found.unsure as i32);
                        ui.set_uncompared(found.uncompared as i32);
                        ui.set_moved(found.moved);
                        ui.set_renumbered(found.renumbered);
                        ui.set_incomplete(found.incomplete);
                        work.painter = paint(&found.docs, &work.post, &work.cancel);
                        work.changes = found.changes;
                        let [old, new] = found.docs;
                        let [old_name, new_name] = work.names.clone();
                        work.files = Some([file(old_name, old), file(new_name, new)]);
                        work.sort();
                        done = true;
                    }
                    Answer::Drawn(at, key, pixels) => {
                        work.drawing.remove(&(at, key));
                        if let (Some(files), Some(pixels)) = (&mut work.files, pixels) {
                            files[at].cache.insert(key, pixels, false, &[]);
                        }
                        ui.set_version(ui.get_version().wrapping_add(1));
                    }
                }
            }
        }
        if done {
            ui.set_busy(false);
            self.show(win);
        }
    }

    /// Show the files and the changes, from the first one.
    fn show(&self, win: &ViewerWindow) {
        let ui = win.global::<Comparing>();
        let work = self.work.borrow();
        let Some((work, files)) = work.as_ref().and_then(|w| Some((w, w.files.as_ref()?))) else {
            return;
        };
        ui.set_old(sheets(&files[work.file(0)]));
        ui.set_new(sheets(&files[work.file(1)]));
        let rows: Vec<CompareRow> = work.changes.iter().map(|c| work.row(c)).collect();
        ui.set_current(if rows.is_empty() { -1 } else { 0 });
        ui.set_rows(Rc::new(VecModel::from(rows)).into());
        ui.set_version(ui.get_version().wrapping_add(1));
        ui.set_jumps(ui.get_jumps().wrapping_add(1));
    }
}

/// Nothing is known yet.
fn reset(win: &ViewerWindow, open: bool) {
    let ui = win.global::<Comparing>();
    ui.set_busy(open);
    ui.set_progress(0.0);
    ui.set_problem("".into());
    ui.set_locked(false);
    ui.set_wrong(false);
    ui.set_rows(Default::default());
    ui.set_current(-1);
    ui.set_old(CompareFile::default());
    ui.set_new(CompareFile::default());
    ui.set_pictures(0);
    ui.set_scans(0);
    ui.set_unsure(0);
    ui.set_uncompared(0);
    ui.set_moved(false);
    ui.set_renumbered(false);
    ui.set_incomplete(false);
    ui.set_open(open);
}

fn file(name: String, doc: Arc<Document>) -> File {
    let mut above = vec![0.0];
    let mut all = 0.0;
    for page in doc.pages() {
        all += page.height;
        above.push(all);
    }
    File {
        name,
        doc,
        above,
        cache: LruCache::new(CACHE),
    }
}

fn sheets(file: &File) -> CompareFile {
    let sheets: Vec<CompareSheet> = file
        .doc
        .pages()
        .iter()
        .map(|p| CompareSheet {
            w: p.width,
            h: p.height,
        })
        .collect();
    CompareFile {
        name: file.name.as_str().into(),
        widest: sheets.iter().map(|s| s.w).fold(1.0, f32::max),
        sheets: Rc::new(VecModel::from(sheets)).into(),
    }
}

fn open(bytes: Vec<u8>, password: Option<&str>, limits: Limits) -> Result<Arc<Document>, Answer> {
    match Document::open_with(bytes.clone(), password, limits) {
        Ok(doc) => Ok(Arc::new(doc)),
        Err(Error::PasswordRequired) => Err(Answer::Locked {
            bytes,
            wrong: password.is_some(),
        }),
        Err(err) => {
            tracing::warn!(%err, "a file to compare with cannot be opened");
            Err(Answer::Failed)
        }
    }
}

/// Open the other file and compare in the background.
fn run(work: &Work, open: impl FnOnce() -> Result<Arc<Document>, Answer> + Send + 'static) {
    let (post, cancel) = (work.post.clone(), Arc::clone(&work.cancel));
    let showing = Arc::clone(&work.showing);
    let started = std::thread::Builder::new()
        .name("wathaeq-compare".into())
        .spawn(move || {
            let answer = answer(open, showing, &cancel, |part| {
                post.send(Answer::Progress(part));
            });
            if let Some(answer) = answer.filter(|_| !cancel.load(Ordering::Relaxed)) {
                post.send(answer);
            }
        });
    if let Err(err) = started {
        tracing::error!(%err, "cannot start comparing");
        work.post.send(Answer::Failed);
    }
}

/// A file can hold something that no part of the program expects. `None` when `work` broke off.
fn guarded<T>(work: impl FnOnce() -> T) -> Option<T> {
    let done = catch_unwind(AssertUnwindSafe(work));
    if done.is_err() {
        tracing::error!("comparing broke off");
    }
    done.ok()
}

/// What to say about the file that `open` gives and the one that is showing. There is always an
/// answer, except when cancelled.
fn answer(
    open: impl FnOnce() -> Result<Arc<Document>, Answer>,
    showing: Arc<Document>,
    cancel: &AtomicBool,
    progress: impl FnMut(f32),
) -> Option<Answer> {
    let other = match guarded(open) {
        Some(Ok(other)) => other,
        Some(Err(answer)) => return Some(answer),
        None => return Some(Answer::Failed),
    };
    match guarded(|| compare([other, showing], cancel, progress)) {
        Some(found) => found.map(|found| Answer::Done(Box::new(found))),
        None => Some(Answer::Broken),
    }
}

/// The text of a page without the letters that a cropped page hides. Those are blank here, so that
/// the places of the others stay the same.
fn seen(doc: &Document, page: usize, text: &PageText) -> Option<PageText> {
    let info = doc.page_info(page).ok()?;
    let shown = on_paper(text, info, 0..text.text.len());
    if shown.iter().map(|r| r.len()).sum::<usize>() == text.text.len() {
        return None;
    }
    let mut out = String::with_capacity(text.text.len());
    let mut ranges = shown.iter().peekable();
    for (at, c) in text.text.char_indices() {
        while ranges.next_if(|r| r.end <= at).is_some() {}
        if c == '\n' || ranges.peek().is_some_and(|r| r.start <= at) {
            out.push(c);
        } else {
            out.extend(std::iter::repeat_n(' ', c.len_utf8()));
        }
    }
    Some(PageText {
        text: out,
        ..PageText::default()
    })
}

/// The paints of a page that are no letters.
fn drawings(text: &PageText) -> Vec<&(Rect, SourcePaint)> {
    let is_text = |p: &SourcePaint| matches!(p, SourcePaint::Text(_) | SourcePaint::Type3(_));
    text.paints.iter().filter(|p| !is_text(&p.1)).collect()
}

/// A page has something whose look is not known without drawing it.
fn has_picture(text: &PageText) -> bool {
    let image = |p: &(Rect, SourcePaint)| matches!(p.1, SourcePaint::Image);
    text.complex_paint || text.paints.iter().any(image)
}

/// Where the pictures on a page are.
fn images(text: &PageText) -> impl Iterator<Item = &Rect> {
    let paints = text.paints.iter();
    paints
        .filter(|p| matches!(p.1, SourcePaint::Image))
        .map(|p| &p.0)
}

/// Nothing is drawn on the page.
fn is_blank(text: &PageText) -> bool {
    !text.complex_paint && text.paints.is_empty()
}

fn is_near(a: &Rect, b: &Rect, by: f32) -> bool {
    let near = |a: f32, b: f32| (a - b).abs() <= by;
    near(a.x, b.x) && near(a.y, b.y) && near(a.x + a.w, b.x + b.w) && near(a.y + a.h, b.y + b.h)
}

fn same_shape(a: &PaintShape, b: &PaintShape) -> bool {
    let near =
        |(a, b): (&[f32; 2], &[f32; 2])| (a[0] - b[0]).abs() <= NEAR && (a[1] - b[1]).abs() <= NEAR;
    let same_line =
        |(a, b): (&Vec<[f32; 2]>, &Vec<[f32; 2]>)| a.len() == b.len() && a.iter().zip(b).all(near);
    a.even_odd == b.even_odd
        && a.contours.len() == b.contours.len()
        && a.contours.iter().zip(&b.contours).all(same_line)
        && a.clips.len() == b.clips.len()
        && a.clips.iter().zip(&b.clips).all(|(a, b)| same_shape(a, b))
}

/// One drawing of each page.
fn same_drawing(
    (old, a): (&PageText, &(Rect, SourcePaint)),
    (new, b): (&PageText, &(Rect, SourcePaint)),
) -> bool {
    let shape = |text: &PageText, n: u32| text.shapes.get(n as usize).cloned();
    is_near(&a.0, &b.0, NEAR)
        && match (a.1, b.1) {
            (SourcePaint::Fill(x), SourcePaint::Fill(y))
            | (SourcePaint::Thin(x), SourcePaint::Thin(y))
            | (SourcePaint::Rule(x), SourcePaint::Rule(y)) => x == y,
            (SourcePaint::Shape(x, m), SourcePaint::Shape(y, n)) => {
                let shapes = (shape(old, m), shape(new, n));
                x == y && matches!(shapes, (Some(a), Some(b)) if same_shape(&a, &b))
            }
            (SourcePaint::Image, SourcePaint::Image) => true,
            _ => false,
        }
}

/// Lines, boxes and other drawings are the same on both pages.
fn same_drawings(old: &PageText, new: &PageText) -> bool {
    let (a, b) = (drawings(old), drawings(new));
    let mut both = a.iter().zip(&b);
    a.len() == b.len() && both.all(|(a, b)| same_drawing((old, *a), (new, *b)))
}

/// Where the drawings are that only one of the pages has. Some between them can be the same.
fn other_drawings(old: &PageText, new: &PageText) -> Vec<Rect> {
    let all = [drawings(old), drawings(new)];
    let (mut a, mut b) = (all[0].as_slice(), all[1].as_slice());
    while let (Some((x, left)), Some((y, others))) = (a.split_first(), b.split_first()) {
        if !same_drawing((old, *x), (new, *y)) {
            break;
        }
        (a, b) = (left, others);
    }
    while let (Some((x, left)), Some((y, others))) = (a.split_last(), b.split_last()) {
        if !same_drawing((old, *x), (new, *y)) {
            break;
        }
        (a, b) = (left, others);
    }
    a.iter().chain(b).map(|d| d.0).collect()
}

/// Where words have another color. Both pages have the same words.
fn recolored(old: &PageText, new: &PageText) -> Pair<Vec<Rect>> {
    let inks = |text: &PageText| -> Vec<(Rect, [u8; 3])> {
        let paints = text.paints.iter();
        paints
            .filter_map(|(r, paint)| match paint {
                SourcePaint::Text(c) | SourcePaint::Type3(c) => Some((*r, *c)),
                _ => None,
            })
            .collect()
    };
    let (a, b) = (inks(old), inks(new));
    if a.len() == b.len() && a.iter().zip(&b).all(|(a, b)| is_near(&a.0, &b.0, NEAR)) {
        let both = a.into_iter().zip(b).filter(|(a, b)| a.1 != b.1);
        let (a, b) = both.map(|(a, b)| (a.0, b.0)).unzip();
        return [a, b];
    }
    // The lines are broken elsewhere: colors that only one of the pages has.
    let only = |a: &[(Rect, [u8; 3])], b: &[(Rect, [u8; 3])]| -> Vec<Rect> {
        let there: HashSet<[u8; 3]> = b.iter().map(|i| i.1).collect();
        let left = a.iter().filter(|i| !there.contains(&i.1));
        left.map(|i| i.0).collect()
    };
    [only(&a, &b), only(&b, &a)]
}

/// What is compared, page by page.
struct Looking<'a> {
    docs: &'a Pair<Arc<Document>>,
    found: &'a Comparison,
}

impl Looking<'_> {
    fn text(&self, file: usize, page: usize) -> Option<&PageText> {
        self.docs[file].page_text(page).ok()
    }

    /// Pictures take up half of the page or more, as on a scan with text behind it.
    fn is_scan(&self, file: usize, page: usize) -> bool {
        let (w, h) = self.size(file, page);
        let covered = |text: &PageText| images(text).map(|r| r.w * r.h).sum::<f32>();
        self.text(file, page)
            .is_none_or(|text| covered(text) >= w * h / 2.0)
    }

    /// How to compare two pages without words.
    fn wordless(&self, a: usize, b: usize) -> How {
        let (Some(old), Some(new)) = (self.text(0, a), self.text(1, b)) else {
            return How::Scan;
        };
        let pictured = has_picture(old) || has_picture(new);
        if pictured && !is_blank(old) && !is_blank(new) {
            How::Scan
        } else {
            How::All(FINE)
        }
    }

    /// The letters stand at the same places on both pages. Headers and footers don't count,
    /// because the page numbers in them can be different.
    fn same_places(&self, (a, b): (usize, usize)) -> bool {
        let letters = |file: usize, page: usize| -> Option<Vec<Rect>> {
            let text = self.text(file, page)?;
            let running = self.found.running(file, page);
            let counts = |start: usize, end: usize| {
                !running.iter().any(|r| r.contains(&start))
                    && text
                        .text
                        .get(start..end)
                        .is_none_or(|t| !t.trim().is_empty())
            };
            let glyphs = text.glyphs.iter();
            let glyphs = glyphs.filter(|g| counts(g.byte_start, g.byte_end));
            Some(glyphs.map(|g| g.rect).collect())
        };
        match (letters(0, a), letters(1, b)) {
            (Some(a), Some(b)) => {
                a.len() == b.len() && a.iter().zip(&b).all(|(a, b)| is_near(a, b, NEAR_LETTER))
            }
            _ => false,
        }
    }

    /// Where the letters of page numbers are that are not the same on the two pages, and those that
    /// a longer number moved. Nothing else in a header or footer is left out.
    fn numbered(&self, pages: (usize, usize)) -> Vec<Rect> {
        let (Some(old), Some(new)) = (self.text(0, pages.0), self.text(1, pages.1)) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for paged in self.found.paged(pages) {
            let [a, b] = [(old, 0), (new, 1)]
                .map(|(text, file)| Numbered::of(text, &paged.line[file], &paged.numbers[file]));
            let upright = matches!(old.rotation % 360, 90 | 270);
            out.extend(moved_by_numbers(&a, &b, upright));
            out.extend(a.numbers.into_iter().chain(b.numbers).flatten());
        }
        out
    }

    /// Lines, boxes and other drawings are the same on both pages.
    fn drawn_alike(&self, a: usize, b: usize) -> bool {
        let texts = self.text(0, a).zip(self.text(1, b));
        texts.is_some_and(|(old, new)| same_drawings(old, new))
    }

    /// One of the pages has drawings that `PageText::paints` does not tell of.
    fn is_complex(&self, a: usize, b: usize) -> bool {
        let texts = [self.text(0, a), self.text(1, b)];
        texts.iter().flatten().any(|text| text.complex_paint)
    }

    /// Something was drawn at one of these places, or so close that it was not compared either, on
    /// only one of the pages.
    fn has_other_drawing_at(&self, a: usize, b: usize, places: &[Rect]) -> bool {
        let texts = self.text(0, a).zip(self.text(1, b));
        texts.is_some_and(|(old, new)| {
            let near = |r: &Rect| places.iter().any(|p| touches_near(r, p, BESIDE));
            other_drawings(old, new).iter().any(near)
        })
    }

    /// The points on a drawing that only one of the pages has.
    fn on_other_drawings(&self, a: usize, b: usize) -> impl Fn(f32, f32) -> bool {
        let texts = self.text(0, a).zip(self.text(1, b));
        let other = texts.map_or_else(Vec::new, |(old, new)| other_drawings(old, new));
        move |x: f32, y: f32| other.iter().any(|r| holds(r, 1.0, x, y))
    }

    /// The points that are on a picture of either page.
    fn on_pictures(&self, a: usize, b: usize) -> impl Fn(f32, f32) -> bool + '_ {
        let texts = [self.text(0, a), self.text(1, b)];
        move |x: f32, y: f32| {
            let mut texts = texts.iter().flatten();
            texts.any(|t| images(t).any(|r| holds(r, 0.0, x, y)))
        }
    }

    /// The letters of either page that the other one does not have at the same place: those of the
    /// changes, and those that moved.
    fn changed_letters(&self, a: usize, b: usize) -> Vec<Rect> {
        let (Some(old), Some(new)) = (self.text(0, a), self.text(1, b)) else {
            return Vec::new();
        };
        let letters = |text: &PageText| -> Vec<(Range<usize>, Rect)> {
            let glyphs = text
                .glyphs
                .iter()
                .map(|g| (g.byte_start..g.byte_end, g.rect));
            let is_seen = |(range, _): &(Range<usize>, Rect)| {
                let letter = text.text.get(range.clone());
                letter.is_none_or(|letter| !letter.trim().is_empty())
            };
            glyphs.filter(is_seen).collect()
        };
        let changed = |file: usize, page: usize| -> Vec<Range<usize>> {
            let parts = self.found.changes.iter();
            let parts = parts.map(|c| if file == 0 { &c.old } else { &c.new });
            let spots = parts.flat_map(|p| &p.spots).filter(|s| s.page == page);
            let mut ranges: Vec<Range<usize>> = spots.map(|s| s.range.clone()).collect();
            ranges.sort_unstable_by_key(|r| r.start);
            ranges
        };
        let (olds, news) = (letters(old), letters(new));
        let (old_squares, new_squares) = (by_square(old, &olds), by_square(new, &news));
        let mut out = Vec::new();
        for (text, all, others, ranges) in [
            (old, &olds, &new_squares, changed(0, a)),
            (new, &news, &old_squares, changed(1, b)),
        ] {
            for (range, r) in all {
                let before = ranges.partition_point(|spot| spot.start < range.end);
                let is_changed = ranges[..before]
                    .last()
                    .is_some_and(|spot| spot.end > range.start);
                let letter = text.text.get(range.clone()).unwrap_or_default();
                let (x, y) = square(r);
                let near = [-1, 0, 1].map(|by: i32| (x.saturating_add(by), y.saturating_add(by)));
                let stays = || {
                    let mut around = near.iter().flat_map(|(x, _)| near.map(|(_, y)| (*x, y)));
                    around.any(|(x, y)| {
                        let there = others.get(&(letter, x, y));
                        there.is_some_and(|all| all.iter().any(|o| is_near(r, o, NEAR_LETTER)))
                    })
                };
                if is_changed || !stays() {
                    out.push(*r);
                }
            }
        }
        out
    }

    /// The points that are close to a letter of either page.
    fn at_letters(&self, a: usize, b: usize) -> impl Fn(f32, f32) -> bool + '_ {
        let texts = [self.text(0, a), self.text(1, b)];
        move |x: f32, y: f32| {
            let mut texts = texts.iter().flatten();
            texts.any(|t| t.glyphs.iter().any(|g| holds(&g.rect, BESIDE, x, y)))
        }
    }

    fn size(&self, file: usize, page: usize) -> (f32, f32) {
        let info = self.docs[file].page_info(page).ok();
        info.map_or((0.0, 0.0), |i| (i.width, i.height))
    }

    /// The places on a page of one of the files.
    fn areas(&self, places: &[Place], file: usize, page: usize) -> Vec<Rect> {
        let (w, h) = self.size(file, page);
        let areas = places.iter().map(|p| Rect {
            x: p.x * w,
            y: p.y * h,
            w: p.w * w,
            h: p.h * h,
        });
        areas.collect()
    }
}

/// The point of a page that a letter begins at, without its fraction.
fn square(r: &Rect) -> (i32, i32) {
    (r.x.floor() as i32, r.y.floor() as i32)
}

/// Letters by what they are and where, so that only a few have to be looked at to find one.
fn by_square<'t>(
    text: &'t PageText,
    letters: &[(Range<usize>, Rect)],
) -> HashMap<(&'t str, i32, i32), Vec<Rect>> {
    let mut squares: HashMap<(&str, i32, i32), Vec<Rect>> = HashMap::new();
    for (range, r) in letters {
        let letter = text.text.get(range.clone()).unwrap_or_default();
        let (x, y) = square(r);
        squares.entry((letter, x, y)).or_default().push(*r);
    }
    squares
}

/// The letters of a header or footer.
struct Numbered {
    /// Those of each page number that is not the same in the other file.
    numbers: Vec<Vec<Rect>>,
    /// The others, by how many of those numbers stand before them.
    others: Vec<Vec<Rect>>,
}

impl Numbered {
    fn of(text: &PageText, line: &Range<usize>, numbers: &[Range<usize>]) -> Self {
        let mut found = Self {
            numbers: vec![Vec::new(); numbers.len()],
            others: vec![Vec::new(); numbers.len() + 1],
        };
        let first = text.glyphs.partition_point(|g| g.byte_end <= line.start);
        for g in text.glyphs[first..]
            .iter()
            .take_while(|g| g.byte_start < line.end)
        {
            let letter = text.text.get(g.byte_start..g.byte_end);
            if letter.is_some_and(|l| l.trim().is_empty()) {
                continue;
            }
            let before = numbers.partition_point(|n| n.end <= g.byte_start);
            if numbers.get(before).is_some_and(|n| n.start < g.byte_end) {
                found.numbers[before].push(g.rect);
            } else {
                found.others[before].push(g.rect);
            }
        }
        found
    }
}

/// The letters beside a page number that stand elsewhere only because it is longer or shorter: the
/// line grew at its end, at its begin, or at both. Others moved for another reason. On an `upright`
/// line the letters stand above each other.
fn moved_by_numbers(old: &Numbered, new: &Numbered, upright: bool) -> Vec<Rect> {
    // Along the line, and across it.
    let along = |r: &Rect| if upright { (r.y, r.h) } else { (r.x, r.w) };
    let across = |r: &Rect| if upright { (r.x, r.w) } else { (r.y, r.h) };
    let near = |a: f32, b: f32| (a - b).abs() <= 2.0 * NEAR_LETTER;
    // Where each number begins, and how much longer it is.
    let mut grown = Vec::new();
    for (a, b) in old.numbers.iter().zip(&new.numbers) {
        let whole = |number: &[Rect]| number.iter().copied().reduce(joined);
        let (Some(a), Some(b)) = (whole(a), whole(b)) else {
            return Vec::new();
        };
        grown.push((along(&a).0, along(&b).1 - along(&a).1));
    }
    let all: f32 = grown.iter().map(|g| g.1).sum();
    if grown.iter().all(|g| near(g.1, 0.0)) {
        return Vec::new();
    }
    // How far a letter is from where the numbers put it.
    let off = |(a, b): &(Rect, Rect), end: f32| {
        let (from, to) = (along(a).0, along(b).0);
        let before = grown.iter().filter(|g| g.0 < from).map(|g| g.1);
        to - from - (before.sum::<f32>() - end * all)
    };
    let as_large = |(a, b): &(Rect, Rect)| {
        near(along(a).1, along(b).1)
            && near(across(a).1, across(b).1)
            && near(across(a).0, across(b).0)
    };
    let together = |letters: &[(Rect, Rect)]| {
        let grew = |end: f32| {
            let first = letters.first().map_or(0.0, |l| off(l, end));
            first.abs() <= NEAR && letters.iter().all(|l| near(off(l, end), first))
        };
        letters.iter().all(as_large) && [0.0, 0.5, 1.0].into_iter().any(grew)
    };
    // Letters that stay are in another column, and not a word further.
    let is_far = |(a, b): &(Rect, Rect), (c, d): &(Rect, Rect)| {
        [(a, c), (b, d)].into_iter().all(|(a, b)| {
            let ((from, size), (other, long)) = (along(a), along(b));
            (other - from - size).max(from - other - long) >= 2.0 * across(a).1
        })
    };
    let mut out = Vec::new();
    for (at, (a, b)) in old.others.iter().zip(&new.others).enumerate() {
        if a.len() != b.len() {
            continue;
        }
        let both: Vec<(Rect, Rect)> = a.iter().copied().zip(b.iter().copied()).collect();
        let stays = |(a, b): &(Rect, Rect)| is_near(a, b, NEAR_LETTER);
        let Some(first) = both.iter().position(stays) else {
            if together(&both) {
                out.extend(both.iter().flat_map(|(a, b)| [*a, *b]));
            }
            continue;
        };
        let last = both.iter().rposition(stays).unwrap_or(first);
        // Those right after the number before them, and those right before the next one.
        let (after, before) = (&both[..first], &both[last + 1..]);
        let after_moved = at > 0 && first > 0 && is_far(&both[first - 1], &both[first]);
        if after_moved && together(after) {
            out.extend(after.iter().flat_map(|(a, b)| [*a, *b]));
        }
        let has_next = at < grown.len() && !before.is_empty();
        if has_next && is_far(&both[last], &both[last + 1]) && together(before) {
            out.extend(before.iter().flat_map(|(a, b)| [*a, *b]));
        }
    }
    out
}

/// The point is in `r`, or this close to it.
fn holds(r: &Rect, near: f32, x: f32, y: f32) -> bool {
    x >= r.x - near && x <= r.x + r.w + near && y >= r.y - near && y <= r.y + r.h + near
}

fn touches_near(a: &Rect, b: &Rect, near: f32) -> bool {
    a.x <= b.x + b.w + near
        && b.x <= a.x + a.w + near
        && a.y <= b.y + b.h + near
        && b.y <= a.y + a.h + near
}

fn is_within(a: &Rect, b: &Rect) -> bool {
    // A little more than the letters is marked around them.
    let more = 4.0;
    a.x >= b.x - more
        && a.y >= b.y - more
        && a.x + a.w <= b.x + b.w + more
        && a.y + a.h <= b.y + b.h + more
}

/// The box around both.
fn joined(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    Rect {
        x,
        y,
        w: (a.x + a.w).max(b.x + b.w) - x,
        h: (a.y + a.h).max(b.y + b.h) - y,
    }
}

/// How two pages are compared.
#[derive(Clone, Copy)]
enum How {
    /// Everything on them, drawn at this scale.
    All(f32),
    /// Only their pictures, because the words are at other places.
    Pictures,
    /// Their pictures, and the drawings that only one of them has. Their words are not the same, and
    /// are compared as words.
    Edited,
    /// Only whether they are the same in every dot. Two scans of one sheet never lie the same, and
    /// what is different between them says nothing about the sheet.
    Scan,
}

/// Pages to compare by their look, and what is not compared that way.
#[derive(Default)]
struct Plan {
    pairs: Vec<(usize, usize, How)>,
    pictures: usize,
    uncompared: usize,
    moved: bool,
    /// Words with another color, on pages that belong together.
    colored: HashMap<(usize, usize), Pair<Vec<Rect>>>,
}

impl Plan {
    /// Decide about the pages that have words.
    fn worded(&mut self, look: &Looking<'_>, pairs: &[(usize, usize)]) {
        let changes = look.found.changes.iter();
        let changed: HashSet<(usize, usize)> = changes
            .flat_map(|c| [(0, &c.old), (1, &c.new)])
            .flat_map(|(file, p)| p.spots.iter().map(move |s| (file, s.page)))
            .collect();
        for &(a, b) in pairs {
            let (Some(old), Some(new)) = (look.text(0, a), look.text(1, b)) else {
                continue;
            };
            let pictured = has_picture(old) || has_picture(new) || !same_drawings(old, new);
            let scan = || look.is_scan(0, a) || look.is_scan(1, b);
            if changed.contains(&(0, a)) || changed.contains(&(1, b)) {
                if pictured {
                    let how = if scan() { How::Scan } else { How::Edited };
                    self.pictures += 2;
                    self.pairs.push((a, b, how));
                }
                continue;
            }
            let colored = recolored(old, new);
            if colored.iter().any(|c| !c.is_empty()) {
                self.colored.insert((a, b), colored);
            }
            let same_places = look.same_places((a, b));
            let how = if !pictured {
                same_places.then_some(How::All(QUICK))
            } else if scan() {
                Some(How::Scan)
            } else if same_places {
                Some(How::All(FINE))
            } else {
                // Where the pictures are has to be known, and the same.
                let known = !old.complex_paint && !new.complex_paint && same_drawings(old, new);
                known.then_some(How::Pictures)
            };
            self.moved |= !same_places;
            if let Some(how) = how {
                self.pictures += if pictured { 2 } else { 0 };
                self.pairs.push((a, b, how));
            } else {
                self.uncompared += usize::from(pictured);
            }
        }
        for file in [0, 1] {
            let wordless = look.found.wordless.iter();
            let wordless = wordless.flat_map(|w| if file == 0 { &w.old } else { &w.new });
            let paired = pairs.iter().map(|p| if file == 0 { &p.0 } else { &p.1 });
            let done: HashSet<usize> = wordless.chain(paired).copied().collect();
            for page in (0..look.docs[file].page_count()).filter(|p| !done.contains(p)) {
                let bare = |t: &PageText| !t.complex_paint && drawings(t).is_empty();
                if look.text(file, page).is_none_or(bare) {
                    self.moved = true;
                } else {
                    self.uncompared += 1;
                }
            }
        }
    }
}

/// Pages without words that may belong together. One is missing for a page that was added or
/// removed.
type Group = Vec<(Option<usize>, Option<usize>)>;

/// Which pages without words belong together, by a small picture of each. The last value says
/// whether something of them could not be drawn. `None` when cancelled.
fn pair_wordless(
    docs: &Pair<Arc<Document>>,
    found: &Comparison,
    cancel: &AtomicBool,
) -> Option<(Vec<Group>, bool)> {
    let mut groups = Vec::new();
    let mut incomplete = false;
    for group in &found.wordless {
        if group.old.is_empty() || group.new.is_empty() {
            let old = group.old.iter().map(|p| (Some(*p), None));
            groups.push(
                old.chain(group.new.iter().map(|p| (None, Some(*p))))
                    .collect(),
            );
            continue;
        }
        let mut looks = |file: usize, pages: &[usize]| {
            let doc = &docs[file];
            let mut out: HashMap<usize, Look> = HashMap::new();
            let mut cache = RenderCache::new();
            for (at, &page) in pages.iter().enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                if at.is_multiple_of(TOGETHER) {
                    cache = RenderCache::new();
                }
                let drawn = guarded(|| {
                    let info = doc.page_info(page).ok()?;
                    let scale = 160.0 / info.width.max(info.height).max(1.0);
                    let options = RenderOptions::default();
                    let drawn =
                        render_checked_with_cache(doc, page, scale, options, cancel, &cache);
                    drawn.ok().map(|picture| Look::of(&picture))
                });
                match drawn {
                    Some(Some(look)) => {
                        out.insert(page, look);
                    }
                    broken => {
                        incomplete = true;
                        if broken.is_none() {
                            cache = RenderCache::new();
                        }
                    }
                }
            }
            Some(out)
        };
        let (old, new) = (looks(0, &group.old)?, looks(1, &group.new)?);
        groups.push(pair_by_look(group, cancel, |a, b| {
            match (old.get(&a), new.get(&b)) {
                (Some(a), Some(b)) => a.alike(b),
                _ => 0.0,
            }
        })?);
    }
    Some((groups, incomplete))
}

/// `None` when cancelled.
fn compare(
    docs: Pair<Arc<Document>>,
    cancel: &AtomicBool,
    mut progress: impl FnMut(f32),
) -> Option<Found> {
    let mut words = Comparer::new();
    let mut incomplete = false;
    let all = docs[0].page_count() + docs[1].page_count();
    let mut read = 0;
    let mut told = 0;
    for (file, doc) in docs.iter().enumerate() {
        for page in 0..doc.page_count() {
            let empty = PageText::default();
            let found = guarded(|| {
                let text = doc.page_text_cancellable(page, cancel).ok()?;
                Some((text, seen(doc, page, text)))
            });
            let (text, shown) = found.flatten().unwrap_or_else(|| {
                incomplete = true;
                (&empty, None)
            });
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            incomplete |= text.truncated || text.unknown_letters;
            let text = shown.as_ref().unwrap_or(text);
            if file == 0 {
                words.add_old(text);
            } else {
                words.add_new(text);
            }
            read += 1;
            let percent = read * 100 / all.max(1);
            if percent > told {
                told = percent;
                progress(READING * read as f32 / all as f32);
            }
        }
    }
    let mut found = words.finish(cancel)?;

    let worded = found.pairs.clone();
    let (wordless, bad) = pair_wordless(&docs, &found, cancel)?;
    incomplete |= bad;
    let both = wordless.iter().flatten().filter_map(|p| p.0.zip(p.1));
    let both: Vec<(usize, usize)> = both.collect();
    found.pair_wordless(&both);
    let look = Looking {
        docs: &docs,
        found: &found,
    };
    let mut plan = Plan {
        pictures: wordless
            .iter()
            .flatten()
            .flat_map(|p| [p.0, p.1])
            .flatten()
            .count(),
        pairs: both
            .iter()
            .map(|&(a, b)| (a, b, look.wordless(a, b)))
            .collect(),
        ..Plan::default()
    };
    plan.worded(&look, &worded);

    // What each pair gave, to be added when all are done.
    let mut looks = Vec::new();
    let mut unlike = HashSet::new();
    let mut unsure = 0;
    let mut caches = [RenderCache::new(), RenderCache::new()];
    let count = plan.pairs.len();
    for (at, &(a, b, how)) in plan.pairs.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        progress(READING + (1.0 - READING) * at as f32 / count as f32);
        if at.is_multiple_of(TOGETHER) {
            caches = [RenderCache::new(), RenderCache::new()];
        }
        let but = look.numbered((a, b));
        // Letters that stay as they are hide the same on both pages.
        let changed = if matches!(how, How::Edited) {
            look.changed_letters(a, b)
        } else {
            Vec::new()
        };
        let seen = guarded(|| {
            let scale = if let How::All(scale) = how {
                scale
            } else {
                FINE
            };
            let mut old = Sheet::of(&docs[0], a, scale, cancel, &caches[0]).ok()?;
            let mut new = Sheet::of(&docs[1], b, scale, cancel, &caches[1]).ok()?;
            let sheets = (&mut old, &mut new);
            let (w, h) = look.size(0, a);
            let away = |by: f32, x: f32, y: f32| !but.iter().any(|r| holds(r, by, x * w, y * h));
            // A little of a letter lies outside of its box, and a place is a little larger than
            // what is in it.
            let counts = |x: f32, y: f32| away(BESIDE, x, y);
            let exactly = |x: f32, y: f32| away(1.5, x, y);
            // Words with another color are listed for it.
            let colored: Vec<Rect> = plan
                .colored
                .get(&(a, b))
                .into_iter()
                .flatten()
                .flatten()
                .copied()
                .collect();
            let unlisted = |x: f32, y: f32| {
                exactly(x, y) && !colored.iter().any(|r| holds(r, 1.0, x * w, y * h))
            };
            let found = match how {
                How::All(_) => differences(sheets.0, sheets.1, counts, unlisted, cancel)?,
                How::Pictures => {
                    let (pictures, letters) = (look.on_pictures(a, b), look.at_letters(a, b));
                    // A picture is not listed for the letters on it, which moved. But what is
                    // under them was not compared then.
                    let noted = |x: f32, y: f32| pictures(x * w, y * h) && unlisted(x, y);
                    let listed = |x: f32, y: f32| {
                        let (px, py) = (x * w, y * h);
                        pictures(px, py) && counts(x, y) && !letters(px, py)
                    };
                    differences(sheets.0, sheets.1, listed, noted, cancel)?
                }
                How::Edited => {
                    let pictures = look.on_pictures(a, b);
                    let letters = |x: f32, y: f32| changed.iter().any(|r| holds(r, BESIDE, x, y));
                    let drawings = look.on_other_drawings(a, b);
                    // Some of the drawings are at places that nobody knows.
                    let anywhere = look.is_complex(a, b);
                    // Other words hide other parts of a picture, so what is under them is noted. On
                    // a drawing that is the same they are only words.
                    let noted = |x: f32, y: f32| {
                        let (px, py) = (x * w, y * h);
                        let drawn = || (anywhere || drawings(px, py)) && !letters(px, py);
                        unlisted(x, y) && (pictures(px, py) || drawn())
                    };
                    let listed = |x: f32, y: f32| {
                        let (px, py) = (x * w, y * h);
                        (pictures(px, py) || drawings(px, py)) && counts(x, y) && !letters(px, py)
                    };
                    differences(sheets.0, sheets.1, listed, noted, cancel)?
                }
                How::Scan => {
                    if !same(sheets.0, sheets.1, exactly, cancel)? {
                        unlike.insert((a, b));
                    }
                    Difference::default()
                }
            };
            Some((found, old.is_partial() || new.is_partial()))
        });
        if seen.is_none() {
            caches = [RenderCache::new(), RenderCache::new()];
        }
        let Some((difference, partial)) = seen.flatten() else {
            incomplete = true;
            continue;
        };
        incomplete |= partial;
        let Difference {
            places,
            more,
            dots,
            faint,
        } = difference;
        let mut listed = plan.colored.contains_key(&(a, b));
        if !places.is_empty() {
            let colored = plan.colored.remove(&(a, b)).unwrap_or_default();
            let mut areas = [look.areas(&places, 0, a), look.areas(&places, 1, b)];
            for (areas, more) in areas.iter_mut().zip(colored) {
                let new = more.into_iter();
                let new = new.filter(|r| !areas.iter().any(|a| is_within(r, a)));
                let new: Vec<Rect> = new.collect();
                areas.extend(new);
            }
            listed |= areas.iter().any(|a| !a.is_empty());
            let [old, new] = areas;
            looks.push((Some((a, old)), Some((b, new))));
        }
        // A box can be drawn as a line, or before another one, and look the same.
        let is_unsure = || {
            if !but.is_empty() && look.has_other_drawing_at(a, b, &but) {
                return true;
            }
            // Part of a drawing that is not the same lies under letters that are not the same either.
            if look.has_other_drawing_at(a, b, &changed) {
                return true;
            }
            if !listed {
                return dots && !look.drawn_alike(a, b);
            }
            let (w, h) = look.size(0, a);
            let other = look.on_other_drawings(a, b);
            faint.iter().any(|(x, y)| other(x * w, y * h))
        };
        if more || is_unsure() {
            unsure += 1;
        }
    }
    let edited = plan.pairs.iter();
    let edited = edited.filter(|p| matches!(p.2, How::Edited)).count();
    tracing::info!(
        pairs = count,
        edited,
        changed_looks = looks.len(),
        unsure,
        uncompared = plan.uncompared,
        "compared pictures and drawings"
    );
    let mut scans = unlike.len();
    for group in &wordless {
        // Which of the scans was added is only known when the others are the same.
        let mut paired = group.iter().filter_map(|p| p.0.zip(p.1));
        let sure = !paired.any(|pair| unlike.contains(&pair));
        for (file, page) in group.iter().filter_map(|p| match *p {
            (Some(page), None) => Some((0, page)),
            (None, Some(page)) => Some((1, page)),
            _ => None,
        }) {
            if !sure && look.text(file, page).is_none_or(has_picture) {
                scans += 1;
                continue;
            }
            let (w, h) = look.size(file, page);
            let (x, y) = (0.0, 0.0);
            let whole = Some((page, vec![Rect { x, y, w, h }]));
            looks.push(if file == 0 {
                (whole, None)
            } else {
                (None, whole)
            });
        }
    }
    // Where nothing else is different, or nothing else was compared.
    let mut colored: Vec<_> = plan.colored.drain().collect();
    colored.sort_unstable_by_key(|c| c.0);
    for ((a, b), [old, new]) in colored {
        looks.push((Some((a, old)), Some((b, new))));
    }
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    for (old, new) in looks {
        found.add_picture(old, new);
    }
    let renumbered = found.is_renumbered();
    Some(Found {
        changes: found.changes,
        docs: docs.clone(),
        // Two pages of each pair, and those without a partner.
        pictures: plan.pictures.saturating_sub(unlike.len() + scans),
        scans,
        unsure,
        uncompared: plan.uncompared,
        moved: plan.moved,
        renumbered,
        incomplete,
    })
}

/// Draw pages in the background until `cancel`, or until nobody can ask any more.
fn paint(
    docs: &Pair<Arc<Document>>,
    post: &Post,
    cancel: &Arc<AtomicBool>,
) -> Option<Sender<(usize, RenderKey)>> {
    let (to, asked) = mpsc::channel::<(usize, RenderKey)>();
    let (docs, post, cancel) = (docs.clone(), post.clone(), Arc::clone(cancel));
    let started = std::thread::Builder::new()
        .name("wathaeq-compare-pages".into())
        .spawn(move || {
            let mut caches = [RenderCache::new(), RenderCache::new()];
            let mut waiting: Vec<(usize, RenderKey)> = Vec::new();
            loop {
                if waiting.is_empty() {
                    let Ok(first) = asked.recv() else { return };
                    waiting.push(first);
                }
                waiting.extend(asked.try_iter());
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                // Whoever still needs these asks again.
                let late = waiting.len().saturating_sub(WAITING);
                for (file, key) in waiting.drain(..late) {
                    post.send(Answer::Drawn(file, key, None));
                }
                let Some((file, key)) = waiting.pop() else {
                    continue;
                };
                let options = RenderOptions {
                    invert_paper: key.invert_paper,
                    ..RenderOptions::default()
                };
                let page =
                    guarded(|| paper::render(&docs[file], key, options, &cancel, &caches[file]));
                let Some(page) = page else {
                    caches = [RenderCache::new(), RenderCache::new()];
                    continue;
                };
                match page {
                    Ok((pixels, _)) => post.send(Answer::Drawn(file, key, Some(pixels))),
                    // Without an answer it is not asked for again, for it would fail again.
                    Err(err) => tracing::warn!(page = key.page, %err, "page render failed"),
                }
            }
        });
    if let Err(err) = started {
        tracing::error!(%err, "cannot start drawing pages");
        return None;
    }
    Some(to)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Arc<Document> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../docs/samples/agreement-en.pdf"
        );
        let bytes = std::fs::read(path).unwrap();
        Arc::new(Document::open(bytes, Limits::attachment()).unwrap())
    }

    #[test]
    fn a_file_that_breaks_the_program_still_gets_an_answer() {
        let never = AtomicBool::new(false);
        let said = answer(|| panic!("a broken file"), sample(), &never, |_| {});
        assert!(matches!(said, Some(Answer::Failed)));
        // Later on.
        let said = answer(
            || Ok(sample()),
            sample(),
            &never,
            |_| panic!("broken later"),
        );
        assert!(matches!(said, Some(Answer::Broken)));
        // And without a fault.
        let said = answer(|| Ok(sample()), sample(), &never, |_| {});
        let Some(Answer::Done(found)) = said else {
            panic!("no answer");
        };
        assert!(found.changes.is_empty() && !found.incomplete);
        assert!(found.uncompared + found.scans + found.unsure == 0 && !found.moved);
        let stop = AtomicBool::new(true);
        assert!(answer(|| Ok(sample()), sample(), &stop, |_| {}).is_none());
    }
}
