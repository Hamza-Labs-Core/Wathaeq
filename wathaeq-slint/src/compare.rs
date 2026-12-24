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
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, Sender},
    Arc,
};
use wathaeq_core::compare::{pair_by_look, Part};
use wathaeq_core::text::SourcePaint;
use wathaeq_core::{Change, Comparer, Document, Error, Limits, PageText, Rect};
use wathaeq_render::looks::{differences, Look};
use wathaeq_render::{render_checked_with_cache, RenderCache, RenderOptions, Rendered};

/// The drawn pages of one file.
const CACHE: usize = 64 * 1024 * 1024;
/// A page is not drawn with more pixels than this.
const MOST_PIXELS: f32 = 8_000_000.0;
/// More pages than this don't wait to be drawn. Those asked for last come first.
const WAITING: usize = 16;
/// How much of the work is reading the text. The rest is comparing pictures.
const READING: f32 = 0.6;

/// The file chosen to compare with is 0, the one that was showing is 1.
type Pair<T> = [T; 2];

enum Answer {
    /// It needs a password, or another one.
    Locked {
        bytes: Vec<u8>,
        wrong: bool,
    },
    Failed,
    Progress(f32),
    Done(Box<Found>),
    Drawn(usize, RenderKey, Option<Pixels>),
}

struct Found {
    docs: Pair<Arc<Document>>,
    changes: Vec<Change>,
    /// Pages without words.
    pictures: usize,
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
            let glyphs = &doc.page_text(p.page).ok()?.glyphs;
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
    let spots = part.spots.iter().filter(|s| s.page == page);
    if let Ok(text) = doc.page_text(page) {
        out.extend(spots.flat_map(|s| text.selection_rects(s.range.clone())));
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
                    Answer::Failed => {
                        ui.set_busy(false);
                        ui.set_problem(
                            if win.get_rtl() {
                                "تعذّر فتح الملف الآخر."
                            } else {
                                "The other file can't be opened."
                            }
                            .into(),
                        );
                    }
                    Answer::Done(found) => {
                        ui.set_pictures(found.pictures as i32);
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
            let answer = match open() {
                Ok(other) => compare([other, showing], &cancel, |part| {
                    post.send(Answer::Progress(part));
                })
                .map(|found| Answer::Done(Box::new(found))),
                Err(answer) => Some(answer),
            };
            if let Some(answer) = answer.filter(|_| !cancel.load(Ordering::Relaxed)) {
                post.send(answer);
            }
        });
    if let Err(err) = started {
        tracing::error!(%err, "cannot start comparing");
        work.post.send(Answer::Failed);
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
            let (text, bad) = match doc.page_text_cancellable(page, cancel) {
                Ok(text) => (text, text.truncated || text.unknown_letters),
                Err(_) => (&empty, true),
            };
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            incomplete |= bad;
            let shown = seen(doc, page, text);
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

    let caches = [RenderCache::new(), RenderCache::new()];
    // A page as a picture, so many pixels on its longer side. It says whether all of it is there.
    let mut draw = |file: usize, page: usize, pixels: f32| -> Option<Rendered> {
        let doc = &docs[file];
        let picture = doc.page_info(page).ok().and_then(|info| {
            let scale = pixels / info.width.max(info.height).max(1.0);
            let options = RenderOptions::default();
            render_checked_with_cache(doc, page, scale, options, cancel, &caches[file]).ok()
        });
        incomplete |= picture.as_ref().is_none_or(|p| p.partial);
        picture
    };
    let mut pairs = Vec::new();
    let mut pictures = 0;
    for group in &found.wordless {
        pictures += group.old.len() + group.new.len();
        if group.old.is_empty() || group.new.is_empty() {
            pairs.extend(group.old.iter().map(|p| (Some(*p), None)));
            pairs.extend(group.new.iter().map(|p| (None, Some(*p))));
            continue;
        }
        let mut looks = |file: usize, pages: &[usize]| {
            let mut out: HashMap<usize, Look> = HashMap::new();
            for &page in pages {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                if let Some(picture) = draw(file, page, 160.0) {
                    out.insert(page, Look::of(&picture));
                }
            }
            Some(out)
        };
        let (old, new) = (looks(0, &group.old)?, looks(1, &group.new)?);
        pairs.extend(pair_by_look(group, |a, b| {
            match (old.get(&a), new.get(&b)) {
                (Some(a), Some(b)) => a.alike(b),
                _ => 0.0,
            }
        }));
    }
    // Pages with the same words can still have another picture.
    for &(a, b) in &found.pairs {
        if let (Ok(old), Ok(new)) = (docs[0].page_text(a), docs[1].page_text(b)) {
            let picture = |text: &PageText| {
                let mut paints = text.paints.iter();
                paints.any(|p| matches!(p.1, SourcePaint::Image))
            };
            if old.text == new.text && (picture(old) || picture(new)) {
                pairs.push((Some(a), Some(b)));
            }
        }
    }
    let count = pairs.len();
    for (at, pair) in pairs.into_iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        progress(READING + (1.0 - READING) * at as f32 / count as f32);
        let size = |file: usize, page: usize| {
            let info = docs[file].page_info(page).ok();
            info.map_or((0.0, 0.0), |i| (i.width, i.height))
        };
        let whole = |file: usize, page: usize| {
            let (w, h) = size(file, page);
            let all = Rect {
                x: 0.0,
                y: 0.0,
                w,
                h,
            };
            Some((page, vec![all]))
        };
        match pair {
            (Some(a), Some(b)) => {
                let (Some(old), Some(new)) = (draw(0, a, 1000.0), draw(1, b, 1000.0)) else {
                    continue;
                };
                let places = differences(&old, &new);
                let on = |file: usize, page: usize| {
                    let (w, h) = size(file, page);
                    let areas = places.iter().map(|p| Rect {
                        x: p.x * w,
                        y: p.y * h,
                        w: p.w * w,
                        h: p.h * h,
                    });
                    Some((page, areas.collect()))
                };
                found.add_picture(on(0, a), on(1, b));
            }
            (Some(a), None) => found.add_picture(whole(0, a), None),
            (None, Some(b)) => found.add_picture(None, whole(1, b)),
            (None, None) => {}
        }
    }
    Some(Found {
        changes: found.changes,
        docs: docs.clone(),
        pictures,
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
            let caches = [RenderCache::new(), RenderCache::new()];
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
                let page = paper::render(&docs[file], key, options, &cancel, &caches[file]);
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
