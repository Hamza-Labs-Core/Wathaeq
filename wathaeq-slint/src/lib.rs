// SPDX-License-Identifier: MPL-2.0
//! Embeddable Slint 1.19.1 component and background-rendered `Session` for Wathaeq.
//!
//! No desktop `winit` dependency is forced here, so both **Bareed Desktop** and
//! **Bareed Mobile** can embed `WathaeqViewer` cleanly. The viewer's chrome uses the shared Maktab
//! design tokens from Maktab-Kit, so a host compiles `ui/viewer.slint` with the kit as its
//! `maktab-kit` library; the standalone `ViewerWindow` (`ui/app.slint`, compiled by `build.rs`)
//! adds the kit's title bar.
//!
//! Unsafe code is confined to Slint's generated VTable glue and the native
//! parent-process checks in hub_parent.

#![deny(unsafe_code)]

mod adding;
mod aside;
mod attached;
mod bookmarks;
mod close;
mod compare;
mod composing;
mod content;
mod data;
mod exports;
mod files;
mod forms;
#[cfg(not(target_arch = "wasm32"))]
#[allow(unsafe_code)]
pub mod hub_parent;
mod layout;
#[cfg(feature = "winit")]
pub mod leaving;
mod links;
mod markup;
mod numbering;
mod page_tools;
mod paper;
mod parts;
mod picture;
mod places;
mod portable;
mod properties;
mod protect;
mod read;
#[cfg(feature = "recent-files")]
pub mod recent;
mod redact;
mod sanitize;
mod save_as;
mod selection;
mod shared;
mod sign;
#[cfg(not(target_arch = "wasm32"))]
mod signatures;
mod smaller;
mod speech;
mod tabs;
mod waiting;
mod watermark;
mod workflows;
mod writing;
pub use close::{file_window_closed, is_closing};
pub use data::data_folder;
use exports::ExportFlightGuard;
/// The words for a comment export, in the window and on the command line.
pub use markup::export_notice;
pub mod drives;
#[cfg(feature = "test-probe")]
pub use paper::{last_raster_stages, mapping_count};
pub mod plural;
pub mod print;
pub use attached::{AttachedStore, Chosen, NotStored};
pub use parts::PartsWriter;
pub use save_as::{save_target, SaveTarget};
#[cfg(feature = "winit")]
#[doc(hidden)]
pub use shared::window_event;
pub use shared::{in_arabic, start_settings};
#[cfg(feature = "test-probe")]
pub use tabs::DriveAnswer;
pub use tabs::TabSet;
pub mod update;

use slint::{ComponentHandle, Image, Model, Rgba8Pixel, SharedPixelBuffer, VecModel};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use wathaeq_core::{
    classify_link, parse_page_list_ordered, parse_page_selection, AtomicInsertSource, BatesConfig,
    CropSpec, Document, EditSession, Error, ImageFormat, Limits, LinkClass, LinkTarget,
    OverlayLayer, OverlayPlacement, PageInfo, PageLabelRange, PageLabelStyle, PageSize, Rect,
    Result, SaveMode, SaveOptions, SearchMatch, WatermarkConfig, WatermarkContent, Written,
};
use wathaeq_render::{
    export_pages_to_images, export_pages_to_images_with, render_checked_with_cache,
    ExportedPageImage, ImageExportOptions, ImageExportSummary, RenderCache, RenderOptions,
    Rendered,
};

pub use wathaeq_render::{PARTIAL_NOTICE, PARTIAL_NOTICE_AR};

slint::include_modules!();
maktab_kit::print_window!(ViewerWindow);

/// Page cache cap (96 MiB, matching `Nosos`).
const PAGE_CACHE_BYTES: usize = 96 * 1024 * 1024;
/// Thumbnail cache cap (12 MiB, matching `Nosos`).
const THUMB_CACHE_BYTES: usize = 12 * 1024 * 1024;

/// Said when a page cannot be drawn, in English and Arabic.
const RENDER_FAILED: [&str; 2] = ["Failed to render a page.", "تعذّر عرض إحدى الصفحات."];
/// While the text of the pages is searched, in English and in Arabic.
const SEARCHING: [&str; 2] = ["Searching…", "جارٍ البحث…"];

type Pixels = SharedPixelBuffer<Rgba8Pixel>;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct RenderKey {
    page: usize,
    scale_q: u32,
    thumbnail: bool,
    rotation: u16,
    invert_paper: bool,
    paper: i32,
}

impl RenderKey {
    /// Quantize scale *downward* (`floor`) so cache-clamped scales never round above budget.
    fn new(page: usize, scale: f32, thumbnail: bool, options: RenderOptions) -> Self {
        let clamped = if scale.is_finite() {
            scale.clamp(0.015625, 8.0)
        } else {
            1.0
        };
        Self {
            page,
            scale_q: ((clamped * 64.0).floor() as u32).max(1),
            thumbnail,
            rotation: options.rotation % 360,
            invert_paper: options.invert_paper,
            paper: 0,
        }
    }

    fn scale(&self) -> f32 {
        (self.scale_q as f32 / 64.0).max(0.015625)
    }
}

struct CachedPage {
    key: RenderKey,
    pixels: Pixels,
    partial: bool,
    bytes: usize,
}

/// Bounded LRU bitmap cache that strictly enforces `used <= budget` and prefers keeping
/// currently visible pages resident.
struct LruCache {
    budget: usize,
    used: usize,
    entries: VecDeque<CachedPage>,
}

impl LruCache {
    fn new(budget: usize) -> Self {
        Self {
            budget,
            used: 0,
            entries: VecDeque::new(),
        }
    }

    fn get(&mut self, key: RenderKey) -> Option<(Pixels, bool)> {
        let pos = self.entries.iter().position(|e| e.key == key)?;
        let item = self.entries.remove(pos)?;
        let res = (item.pixels.clone(), item.partial);
        self.entries.push_back(item);
        Some(res)
    }

    /// Insert an entry while strictly keeping `used <= budget`. Returns `false` if the single
    /// entry exceeds `budget` (existing entries are preserved and `budget` is never exceeded).
    fn insert(&mut self, key: RenderKey, pixels: Pixels, partial: bool, pinned: &[usize]) -> bool {
        let bytes = (pixels.width() as usize)
            .saturating_mul(pixels.height() as usize)
            .saturating_mul(4);
        if bytes > self.budget {
            return false;
        }
        if let Some(pos) = self.entries.iter().position(|e| e.key == key) {
            if let Some(old) = self.entries.remove(pos) {
                self.used = self.used.saturating_sub(old.bytes);
            }
        }
        // Evict non-visible entries first, then stale scales of visible pages, then oldest entry.
        while !self.entries.is_empty() && self.used + bytes > self.budget {
            let victim = self
                .entries
                .iter()
                .position(|e| !pinned.contains(&e.key.page))
                .or_else(|| {
                    self.entries.iter().position(|e| {
                        e.key.scale_q != key.scale_q
                            || e.key.rotation != key.rotation
                            || e.key.invert_paper != key.invert_paper
                            || e.key.paper != key.paper
                    })
                })
                .unwrap_or(0);
            if let Some(evicted) = self.entries.remove(victim) {
                self.used = self.used.saturating_sub(evicted.bytes);
            }
        }
        self.used = self.used.saturating_add(bytes);
        self.entries.push_back(CachedPage {
            key,
            pixels,
            partial,
            bytes,
        });
        true
    }

    /// Remove every picture of `page`, returning the most recent one.
    fn take_page(&mut self, page: usize) -> Option<Pixels> {
        let mut last = None;
        let used = &mut self.used;
        self.entries.retain(|e| {
            if e.key.page != page {
                return true;
            }
            *used = used.saturating_sub(e.bytes);
            last = Some(e.pixels.clone());
            false
        });
        last
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.used = 0;
    }

    #[cfg(any(test, feature = "test-probe"))]
    fn used_bytes(&self) -> usize {
        self.used
    }

    #[cfg(any(test, feature = "test-probe"))]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Generation-tagged LIFO coalescing render queue with completion retirement, cancelled-job
/// replacement, desired-key tracking per slot, and off-screen pruning.
#[derive(Default)]
struct Requests {
    generation: u64,
    last_requested: HashMap<(usize, bool), RenderKey>,
    pending: VecDeque<(u64, RenderKey)>,
    in_flight: Option<(u64, RenderKey, Arc<AtomicBool>)>,
}

impl Requests {
    fn generation(&self) -> u64 {
        self.generation
    }

    fn is_desired(&self, key: RenderKey) -> bool {
        self.last_requested.get(&(key.page, key.thumbnail)) == Some(&key)
    }

    /// Record that `key` is the currently desired raster for its slot (already satisfied from
    /// cache), retiring any superseded in-flight or queued render for the same page/thumb slot.
    fn mark_satisfied(&mut self, key: RenderKey) {
        let slot = (key.page, key.thumbnail);
        self.last_requested.insert(slot, key);
        if let Some((_, job, stop)) = &self.in_flight {
            if (job.page, job.thumbnail) == slot && *job != key {
                stop.store(true, Ordering::Relaxed);
            }
        }
        self.pending
            .retain(|&(_, j)| (j.page, j.thumbnail) != slot || j == key);
    }

    fn request(&mut self, key: RenderKey) -> bool {
        let gen = self.generation;
        let slot = (key.page, key.thumbnail);
        self.last_requested.insert(slot, key);

        // Only coalesce against an active, NOT-cancelled in-flight job!
        if let Some((fg, fk, stop)) = &self.in_flight {
            if *fg == gen && *fk == key && !stop.load(Ordering::Relaxed) {
                return false;
            }
        }
        if self.pending.iter().any(|&(g, k)| g == gen && k == key) {
            return false;
        }
        self.abandon(slot);
        self.pending.retain(|&(_, j)| (j.page, j.thumbnail) != slot);
        self.pending.push_back((gen, key));
        true
    }

    fn start(&mut self) -> Option<(u64, RenderKey, Arc<AtomicBool>)> {
        let (gen, job) = self.pending.pop_back()?;
        let stop = Arc::new(AtomicBool::new(false));
        self.in_flight = Some((gen, job, stop.clone()));
        Some((gen, job, stop))
    }

    fn finish(&mut self, gen: u64, key: RenderKey) {
        if let Some((fg, fk, _)) = &self.in_flight {
            if *fg == gen && *fk == key {
                self.in_flight = None;
            }
        }
    }

    fn abandon(&mut self, slot: (usize, bool)) {
        if let Some((_, job, stop)) = &self.in_flight {
            if (job.page, job.thumbnail) == slot {
                stop.store(true, Ordering::Relaxed);
            }
        }
    }

    fn prune_offscreen(&mut self, visible: &[usize]) {
        let (Some(&min_v), Some(&max_v)) = (visible.iter().min(), visible.iter().max()) else {
            return;
        };
        let lo = min_v.saturating_sub(1);
        let hi = max_v.saturating_add(1);
        self.pending
            .retain(|&(_, k)| k.thumbnail || (k.page >= lo && k.page <= hi));
        if let Some((_, job, stop)) = &self.in_flight {
            if !job.thumbnail && (job.page < lo || job.page > hi) {
                stop.store(true, Ordering::Relaxed);
            }
        }
    }

    fn clear_all(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.last_requested.clear();
        self.pending.clear();
        if let Some((_, _, stop)) = &self.in_flight {
            stop.store(true, Ordering::Relaxed);
        }
        self.generation
    }
}

/// Single-mutex state pairing the active `Document` snapshot, its monotonic `epoch`, and the
/// render `Requests` queue so the background worker can NEVER dequeue a new-epoch request while
/// holding a previous epoch's `Document` or `RenderCache`.
struct RenderQueueState {
    epoch: u64,
    doc: Arc<Document>,
    reqs: Requests,
}

impl RenderQueueState {
    fn new(doc: Arc<Document>) -> Self {
        Self {
            epoch: 0,
            doc,
            reqs: Requests::default(),
        }
    }

    fn advance_doc(&mut self, doc: Arc<Document>) -> u64 {
        self.epoch = self.epoch.wrapping_add(1);
        self.doc = doc;
        self.reqs.clear_all();
        self.epoch
    }

    fn start_for_epoch(
        &mut self,
        cached_epoch: u64,
    ) -> Option<(u64, u64, RenderKey, Arc<AtomicBool>)> {
        if self.epoch != cached_epoch {
            return None;
        }
        self.reqs
            .start()
            .map(|(gen, job, stop)| (self.epoch, gen, job, stop))
    }

    fn finish_for_epoch(&mut self, epoch: u64, gen: u64, key: RenderKey) {
        if self.epoch == epoch {
            self.reqs.finish(gen, key);
        }
    }

    fn accepts_outcome(&self, epoch: u64, gen: u64, key: Option<RenderKey>) -> bool {
        if self.epoch != epoch || self.reqs.generation() != gen {
            return false;
        }
        key.is_none_or(|k| self.reqs.is_desired(k))
    }
}

enum RenderOutcome {
    Ready {
        epoch: u64,
        gen: u64,
        key: RenderKey,
        pixels: Pixels,
        partial: bool,
    },
    Cancelled {
        epoch: u64,
        gen: u64,
        key: RenderKey,
    },
    Failed {
        epoch: u64,
        gen: u64,
    },
}

struct ExportOutcome {
    gen: u64,
    result: std::result::Result<(ImageExportSummary, Vec<String>), String>,
}

/// Queued external document or raster image staged for ordered cross-document merge in Organizer mode.
#[derive(Debug, Clone)]
pub struct MergeQueueItem {
    /// Short display label shown in the Organizer merge list and used for automatic bookmarks.
    pub label: String,
    /// Shared immutable PDF or raster image bytes (avoids redundant copies across queue edits).
    pub bytes: Arc<[u8]>,
    /// Optional password when the queued source is an encrypted PDF.
    pub password: String,
    /// Optional explicit zero-based page list when merging a PDF subset.
    pub pages: Option<Vec<usize>>,
    /// Optional source filesystem path registered for save-target collision protection.
    pub source_path: Option<PathBuf>,
}

use wathaeq_core::search::{snippet, SearchOptions};

struct SearchOutcome {
    gen: u64,
    snippets: Vec<String>,
    matches: Vec<SearchMatch>,
    finished: Option<std::result::Result<bool, ()>>,
    backward: bool,
}

/// Interactive state bridging a `Document` with `WathaeqViewer`.
pub struct Session {
    doc: Arc<Document>,
    edit: EditSession,
    doc_revision: u64,
    // A render-only document. Never passed to save, print, or export.
    layer_view: Option<Arc<Document>>,
    layer_choices: std::collections::BTreeMap<usize, (String, bool)>,
    selected_pages: BTreeSet<usize>,
    organizer_anchor: Option<usize>,
    merge_queue: Vec<MergeQueueItem>,
    /// Files that were chosen or dropped, on their way into the pages or the merge list.
    chosen: Vec<PathBuf>,
    contributing_paths: Vec<PathBuf>,
    /// The file that a save goes to, or lies beside.
    save_place: Option<Rc<RefCell<PathBuf>>>,
    /// Saves it after its drive has answered, while a window shows it.
    late_save: Option<std::rc::Weak<save_as::LateSave>>,
    /// What the last save said, when it could not read all of the file.
    unread: Option<String>,
    /// Adds files after their drive has answered, while a window shows it.
    take_in: Option<std::rc::Weak<adding::TakeIn>>,
    /// Files that were chosen and are not here yet.
    coming: adding::Coming,
    /// The last change, when all it did was to add pages.
    added: Option<adding::Added>,
    title: String,
    options: RenderOptions,
    paper: i32,
    page_cache: LruCache,
    thumb_cache: LruCache,
    recent: RefCell<selection::Recent>,
    selection: Option<selection::Span>,
    selection_anchor: Option<(usize, usize)>,
    matches: Vec<SearchMatch>,
    matches_capped: bool,
    active_match: Option<usize>,
    last_query: String,
    visible_pages: Vec<usize>,
    rows: layout::Rows,
    trail: places::Trail,
    /// The document was asked which way its pages turn.
    asked_direction: bool,
    partial_pages: HashMap<usize, bool>,
    collapsed_outline: HashSet<usize>,
    markup: markup::MarkState,
    /// Changes that wait for the answer to a question, in the order they were asked for.
    pending: Rc<RefCell<Vec<markup::Action>>>,
    forms: forms::FormState,
    marked: redact::Marked,
    /// Locks copies of unsaved changes as the file is locked.
    lock: Option<wathaeq_core::Protection>,
    /// The next change is only one of the outline.
    title_view: Option<Arc<Document>>,
    /// The reader outline is newer than the underlying PDF objects.
    projected_titles: bool,
    /// What waits in the panels for this file, while another tab shows.
    aside: aside::Aside,
    #[cfg(not(target_arch = "wasm32"))]
    signs: signatures::SignState,
    /// The boxes for signatures by page, in the turned view.
    #[cfg(not(target_arch = "wasm32"))]
    sign_boxes: signatures::Boxes,
}

impl Session {
    /// Open a PDF document from raw bytes under `Limits::attachment()`.
    pub fn open(bytes: Vec<u8>) -> Result<Self> {
        Self::open_with_limits(bytes, Limits::attachment(), String::new())
    }

    /// Open a PDF document with explicit `limits` and display filename/title.
    pub fn open_with_limits(bytes: Vec<u8>, limits: Limits, filename: String) -> Result<Self> {
        Self::open_with(bytes, None, limits, filename)
    }

    /// Open a password-protected or unprotected PDF document with explicit `password` and `limits`.
    pub fn open_with_password(
        bytes: Vec<u8>,
        password: &str,
        limits: Limits,
        filename: String,
    ) -> Result<Self> {
        Self::open_with(bytes, Some(password), limits, filename)
    }

    /// Open a PDF document with a password if there is one.
    pub fn open_with(
        bytes: Vec<u8>,
        password: Option<&str>,
        limits: Limits,
        filename: String,
    ) -> Result<Self> {
        let doc = Arc::new(Document::open_with(bytes.clone(), password, limits)?);
        let lock = EditSession::lock_of(&doc, password.unwrap_or_default());
        let mut session = Self::from_document(doc, bytes, filename);
        session.lock = lock;
        Ok(session)
    }

    /// Open a copy of unsaved changes, which is not a PDF.
    fn from_copy(
        copy: &[u8],
        password: Option<&str>,
        limits: Limits,
        filename: String,
    ) -> Result<Self> {
        let mut edit = EditSession::from_recovery(copy, password, limits)?;
        let marks = edit.take_pending_marks();
        let base = Arc::clone(edit.base_document());
        let lock = EditSession::lock_of(&base, password.unwrap_or_default());
        let mut session = Self::from_document(base, Vec::new(), filename);
        session.edit = edit;
        session.lock = lock;
        session.sync_live_document()?;
        session.marked = redact::Marked::back(&session.edit, marks);
        Ok(session)
    }

    fn from_document(doc: Arc<Document>, bytes: Vec<u8>, filename: String) -> Self {
        let edit = EditSession::from_document(Arc::clone(&doc), bytes);
        let doc_revision = edit.revision();
        let marked = redact::Marked::on(&edit);
        let title = doc
            .metadata()
            .title
            .clone()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(filename);
        let mut session = Self {
            doc,
            edit,
            doc_revision,
            layer_view: None,
            layer_choices: Default::default(),
            selected_pages: BTreeSet::new(),
            organizer_anchor: None,
            merge_queue: Vec::new(),
            chosen: Vec::new(),
            contributing_paths: Vec::new(),
            save_place: None,
            late_save: None,
            pending: Rc::default(),
            unread: None,
            take_in: None,
            coming: adding::Coming::default(),
            added: None,
            title,
            options: RenderOptions::default(),
            paper: 0,
            page_cache: LruCache::new(PAGE_CACHE_BYTES),
            thumb_cache: LruCache::new(THUMB_CACHE_BYTES),
            recent: RefCell::default(),
            selection: None,
            selection_anchor: None,
            matches: Vec::new(),
            matches_capped: false,
            active_match: None,
            last_query: String::new(),
            visible_pages: vec![0],
            rows: layout::Rows::default(),
            trail: places::Trail::default(),
            asked_direction: false,
            partial_pages: HashMap::new(),
            collapsed_outline: HashSet::new(),
            markup: markup::MarkState::default(),
            forms: forms::FormState::default(),
            marked,
            lock: None,
            title_view: None,
            projected_titles: false,
            aside: aside::Aside::default(),
            #[cfg(not(target_arch = "wasm32"))]
            signs: signatures::SignState::default(),
            #[cfg(not(target_arch = "wasm32"))]
            sign_boxes: signatures::Boxes::default(),
        };
        session.refresh_layers();
        session.note_opened();
        session
    }

    /// Synchronize the live reader/export `Document` snapshot with `EditSession` whenever edits
    /// (reorder, delete, rotate, insert, crop, labels, overlays, undo/redo) changed the revision.
    ///
    /// Returns `Ok(true)` if `self.doc` was refreshed and caches were invalidated.
    pub fn sync_live_document(&mut self) -> Result<bool> {
        let view = self.title_view.take();
        let rev = self.edit.revision();
        if rev == self.doc_revision {
            return Ok(false);
        }
        let only_titles = view.is_some();
        let new_doc = match view {
            Some(doc) => doc,
            None => self.edit.live_document()?,
        };
        let new_count = new_doc.page_count();
        let old_doc = std::mem::replace(&mut self.doc, new_doc);
        if !only_titles {
            self.refresh_layers();
        }
        self.projected_titles = only_titles;
        if !only_titles {
            *self.recent.get_mut() = Default::default();
        }
        self.doc_revision = rev;
        let only_comments = self.note_live_change();
        if only_titles {
            // Selected text and search results are where they were too.
            return Ok(true);
        }
        if only_comments {
            // Only comments changed: every page, search result and bookmark is where it was.
            self.selection = None;
            self.selection_anchor = None;
            return Ok(true);
        }
        let places = self.edit.page_places();
        let added = self.added.take().filter(|added| added.revision == rev);
        // Something printed over the pages moves none of them.
        if added.is_some() || !self.marked.has_pages(&places) {
            self.coming.pages_changed(added.as_ref());
        }
        self.marked.follow(&self.edit, &old_doc, &self.doc);
        self.page_cache.clear();
        self.thumb_cache.clear();
        self.partial_pages.clear();
        self.selection = None;
        self.selection_anchor = None;
        self.matches.clear();
        self.matches_capped = false;
        self.active_match = None;
        self.last_query.clear();
        self.collapsed_outline.clear();
        self.visible_pages.retain(|&p| p < new_count);
        if self.visible_pages.is_empty() && new_count > 0 {
            self.visible_pages.push(0);
        }
        Ok(true)
    }

    /// Access the non-destructive Phase 2 `EditSession` for page organization & overlays.
    pub fn edit_session(&self) -> &EditSession {
        &self.edit
    }

    /// Mutably access the Phase 2 `EditSession`.
    pub fn edit_session_mut(&mut self) -> &mut EditSession {
        &mut self.edit
    }

    /// Build `OrganizerCard` items reflecting current page order, custom labels, rotations, and selection.
    pub fn organizer_cards(&self) -> Vec<OrganizerCard> {
        self.edit
            .page_summaries()
            .into_iter()
            .map(|s| OrganizerCard {
                page_index: s.index as i32,
                base_page: s.base_page.map(|p| p as i32).unwrap_or(-1),
                label: s.label.into(),
                rotation: s.rotation as i32,
                selected: self.selected_pages.contains(&s.index),
            })
            .collect()
    }

    /// Currently selected 0-based page indices in the Organizer Grid.
    pub fn selected_organizer_pages(&self) -> Vec<usize> {
        self.selected_pages.iter().copied().collect()
    }

    /// Select, toggle (Ctrl/Cmd), or range-extend (Shift) a page in the Organizer Grid.
    pub fn toggle_organizer_page(&mut self, page_idx: usize, additive: bool, range_shift: bool) {
        let count = self.edit.page_count();
        if page_idx >= count {
            return;
        }
        if range_shift {
            let anchor = self
                .organizer_anchor
                .unwrap_or(page_idx)
                .min(count.saturating_sub(1));
            let (lo, hi) = if anchor <= page_idx {
                (anchor, page_idx)
            } else {
                (page_idx, anchor)
            };
            if !additive {
                self.selected_pages.clear();
            }
            for i in lo..=hi {
                self.selected_pages.insert(i);
            }
            self.organizer_anchor = Some(anchor);
        } else if additive {
            if !self.selected_pages.remove(&page_idx) {
                self.selected_pages.insert(page_idx);
            }
            self.organizer_anchor = Some(page_idx);
        } else {
            self.selected_pages.clear();
            self.selected_pages.insert(page_idx);
            self.organizer_anchor = Some(page_idx);
        }
    }

    /// Select pages from a range string (`"1-3, 5"`, `"all"`, `"even"`, `"odd"`, `""`).
    pub fn select_organizer_range(&mut self, spec: &str) -> Result<usize> {
        let count = self.edit.page_count();
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            self.selected_pages.clear();
            self.organizer_anchor = None;
            return Ok(0);
        }
        let parsed = parse_page_selection(trimmed, count)?;
        self.organizer_anchor = parsed.first().copied();
        self.selected_pages = parsed.into_iter().collect();
        Ok(self.selected_pages.len())
    }

    /// Rotate currently selected organizer pages (or all pages if none selected) by `delta_deg`.
    pub fn organize_rotate(&mut self, delta_deg: i32) -> Result<()> {
        let targets: Vec<usize> = if self.selected_pages.is_empty() {
            (0..self.edit.page_count()).collect()
        } else {
            self.selected_pages.iter().copied().collect()
        };
        self.edit.rotate_pages(&targets, delta_deg)
    }

    /// Move currently selected organizer pages earlier (`delta < 0`) or later (`delta > 0`).
    pub fn organize_move(&mut self, delta: i32) -> Result<()> {
        if self.selected_pages.is_empty() {
            return Ok(());
        }
        let sel: Vec<usize> = self.selected_pages.iter().copied().collect();
        let first = sel[0];
        let target = if delta < 0 {
            first.saturating_sub(1)
        } else {
            (first + 1).min(self.edit.page_count().saturating_sub(sel.len()))
        };
        self.edit.move_pages(&sel, target)?;
        self.selected_pages = (target..target + sel.len()).collect();
        self.organizer_anchor = Some(target);
        Ok(())
    }

    /// Drag-reorder a card (or the whole multi-selection containing `from`) to index `to`.
    pub fn organize_drag_move(&mut self, from: usize, to: usize) -> Result<()> {
        let count = self.edit.page_count();
        if from >= count || to >= count || from == to {
            return Ok(());
        }
        if self.selected_pages.contains(&from) && self.selected_pages.len() > 1 {
            let sel: Vec<usize> = self.selected_pages.iter().copied().collect();
            let target = to.min(count.saturating_sub(sel.len()));
            self.edit.move_pages(&sel, target)?;
            self.selected_pages = (target..target + sel.len()).collect();
            self.organizer_anchor = Some(target);
        } else {
            self.edit.move_pages(&[from], to)?;
            self.selected_pages.clear();
            self.selected_pages.insert(to);
            self.organizer_anchor = Some(to);
        }
        Ok(())
    }

    /// Delete currently selected organizer pages (validates >= 1 page remains).
    pub fn organize_delete(&mut self) -> Result<()> {
        let sel: Vec<usize> = self.selected_pages.iter().copied().collect();
        if sel.is_empty() {
            return Ok(());
        }
        self.edit.delete_pages(&sel)?;
        self.selected_pages.clear();
        self.organizer_anchor = None;
        Ok(())
    }

    /// Delete a single organizer page and shift surviving selected indices above `page_idx` down by 1.
    pub fn organize_delete_single(&mut self, page_idx: usize) -> Result<()> {
        self.edit.delete_pages(&[page_idx])?;
        let mut remapped = BTreeSet::new();
        for &idx in &self.selected_pages {
            if idx < page_idx {
                remapped.insert(idx);
            } else if idx > page_idx {
                remapped.insert(idx - 1);
            }
        }
        self.selected_pages = remapped;
        self.organizer_anchor = self.organizer_anchor.and_then(|a| {
            if a == page_idx {
                None
            } else if a > page_idx {
                Some(a - 1)
            } else {
                Some(a)
            }
        });
        Ok(())
    }

    /// Insert a blank A4 page after the last selected page (or at the end).
    pub fn organize_insert_blank(&mut self) -> Result<()> {
        let insert_at = self
            .selected_pages
            .iter()
            .next_back()
            .map(|&p| p + 1)
            .unwrap_or_else(|| self.edit.page_count());
        self.edit.insert_blank_pages(insert_at, 1, PageSize::A4)
    }

    /// Crop currently selected pages (or all pages if none selected) by uniform margins in points.
    pub fn organize_crop_margins(&mut self, margin_pt: f32) -> Result<()> {
        if !margin_pt.is_finite() || margin_pt < 0.0 {
            return Err(Error::InvalidPdf(
                "crop margin must be a finite non-negative number of points".to_string(),
            ));
        }
        let targets: Vec<usize> = if self.selected_pages.is_empty() {
            (0..self.edit.page_count()).collect()
        } else {
            self.selected_pages.iter().copied().collect()
        };
        let m = margin_pt as f64;
        self.edit.crop_pages(
            &targets,
            CropSpec::Margins {
                left: m,
                top: m,
                right: m,
                bottom: m,
            },
        )
    }

    /// Crop currently selected pages (or all pages if none selected) using a normalized 4-edge
    /// visual crop rectangle `(left, top, right, bottom)` in `0.0..=1.0`, mapping cleanly through
    /// each page's effective visible CropBox, `/Rotate`, and current viewer-only rotation.
    pub fn organize_crop_rect(
        &mut self,
        left: f32,
        top: f32,
        right: f32,
        bottom: f32,
    ) -> Result<()> {
        let targets: Vec<usize> = if self.selected_pages.is_empty() {
            (0..self.edit.page_count()).collect()
        } else {
            self.selected_pages.iter().copied().collect()
        };
        self.edit.crop_pages_visual(
            &targets,
            f64::from(left),
            f64::from(top),
            f64::from(right),
            f64::from(bottom),
            self.options.rotation,
        )
    }

    /// Extra filesystem paths of documents/images imported into this editing session
    /// (checked by host save sinks so saving never overwrites any contributing source file).
    pub fn contributing_paths(&self) -> &[PathBuf] {
        &self.contributing_paths
    }

    /// Record an imported source filesystem path for save-target collision protection.
    pub fn record_contributing_path(&mut self, path: PathBuf) {
        if !self.contributing_paths.iter().any(|p| p == &path) {
            drives::ask(&path);
            self.contributing_paths.push(path);
        }
    }

    /// Insert pages from another PDF byte buffer at `at` (clamped to `0..=page_count`).
    pub fn organize_insert_pdf_bytes(
        &mut self,
        bytes: Vec<u8>,
        password: Option<&str>,
        pages: Option<&[usize]>,
        at: usize,
    ) -> Result<usize> {
        let src = Arc::new(Document::open_with(bytes, password, self.edit.limits())?);
        let page_list: Vec<usize> = match pages {
            Some(sel) => sel.to_vec(),
            None => (0..src.page_count()).collect(),
        };
        let inserted = page_list.len();
        let insert_at = at.min(self.edit.page_count());
        self.edit
            .insert_from_document(insert_at, src, Some(&page_list))?;
        Ok(inserted)
    }

    /// Insert a PNG/JPEG/WebP/TIFF raster image as a full-bleed page at `at`.
    pub fn organize_insert_image_bytes(&mut self, bytes: &[u8], at: usize) -> Result<()> {
        let insert_at = at.min(self.edit.page_count());
        self.edit
            .insert_image_page(insert_at, bytes, PageSize::A4, 0.0)
    }

    /// Inspect queued cross-document merge items.
    pub fn merge_queue(&self) -> &[MergeQueueItem] {
        &self.merge_queue
    }

    /// Total bytes currently retained by all queued merge items (buffers + page selection vectors).
    pub fn merge_queue_bytes(&self) -> usize {
        self.merge_queue.iter().fold(0usize, |acc, i| {
            let sel_bytes = i
                .pages
                .as_ref()
                .map_or(0, |p| p.len().saturating_mul(std::mem::size_of::<usize>()));
            acc.saturating_add(i.bytes.len()).saturating_add(sel_bytes)
        })
    }

    /// Enqueue a PDF or raster image buffer for ordered cross-document merging, enforcing both
    /// the aggregate memory cap (`4 × max_input_bytes`, including selection vectors) and the
    /// cumulative minimum page-count cap (`limits.max_pages`) at admission time.
    pub fn merge_queue_add(&mut self, item: MergeQueueItem) -> Result<()> {
        let limits = self.edit.limits();
        if let Some(ref sel) = item.pages {
            if sel.is_empty() {
                return Err(Error::InvalidPdf(
                    "page selection cannot be empty".to_string(),
                ));
            }
            if sel.len() > limits.max_pages {
                return Err(Error::BudgetExceeded(format!(
                    "queued page selection exceeds max_pages ({})",
                    limits.max_pages
                )));
            }
        }
        let queued_min_pages: usize = self.merge_queue.iter().fold(0usize, |acc, it| {
            acc.saturating_add(it.pages.as_ref().map_or(1, Vec::len))
        });
        let item_min_pages = item.pages.as_ref().map_or(1, Vec::len);
        if self
            .edit
            .page_count()
            .saturating_add(queued_min_pages)
            .saturating_add(item_min_pages)
            > limits.max_pages
        {
            return Err(Error::BudgetExceeded(format!(
                "cumulative queued page count exceeds max_pages ({})",
                limits.max_pages
            )));
        }
        let max_queue_bytes = limits.max_input_bytes.saturating_mul(4);
        let item_sel_bytes = item
            .pages
            .as_ref()
            .map_or(0, |p| p.len().saturating_mul(std::mem::size_of::<usize>()));
        let next_total = self
            .merge_queue_bytes()
            .saturating_add(item.bytes.len())
            .saturating_add(item_sel_bytes);
        if next_total > max_queue_bytes {
            return Err(Error::BudgetExceeded(format!(
                "merge queue aggregate size ({next_total} bytes) exceeds limit ({max_queue_bytes} bytes)"
            )));
        }
        self.merge_queue.push(item);
        Ok(())
    }

    /// Reorder a queued merge item by `delta` (`-1` up, `+1` down).
    pub fn merge_queue_move(&mut self, idx: usize, delta: i32) -> bool {
        if idx >= self.merge_queue.len() || delta == 0 {
            return false;
        }
        let target = if delta < 0 {
            idx.saturating_sub((-delta) as usize)
        } else {
            (idx + delta as usize).min(self.merge_queue.len() - 1)
        };
        if target == idx {
            return false;
        }
        let item = self.merge_queue.remove(idx);
        self.merge_queue.insert(target, item);
        true
    }

    /// Remove a queued merge item by index.
    pub fn merge_queue_remove(&mut self, idx: usize) -> bool {
        if idx >= self.merge_queue.len() {
            return false;
        }
        self.merge_queue.remove(idx);
        true
    }

    /// Atomically stage, validate, and insert every queued cross-document merge item in its
    /// current order at `at` as a single undoable operation with automatic top-level bookmarks.
    ///
    /// On ANY failure, zero partial edits are applied and the original queue items are moved back
    /// intact without duplicating their buffers.
    pub fn merge_queue_apply(&mut self, at: usize) -> Result<usize> {
        let items = std::mem::take(&mut self.merge_queue);
        if items.is_empty() {
            return Ok(0);
        }
        let limits = self.edit.limits();
        let min_queued_pages: usize = items.iter().fold(0usize, |acc, item| {
            acc.saturating_add(item.pages.as_ref().map_or(1, Vec::len))
        });
        if self.edit.page_count().saturating_add(min_queued_pages) > limits.max_pages {
            self.merge_queue = items;
            return Err(Error::BudgetExceeded(format!(
                "merged page count exceeds max_pages ({})",
                limits.max_pages
            )));
        }
        let mut staged: Vec<AtomicInsertSource> = Vec::with_capacity(items.len());
        let mut running_pages = self.edit.page_count();
        for item in &items {
            if item.bytes.starts_with(b"%PDF-") {
                if let Some(ref sel) = item.pages {
                    if sel.is_empty() {
                        self.merge_queue = items;
                        return Err(Error::InvalidPdf(
                            "page selection cannot be empty".to_string(),
                        ));
                    }
                }
                let doc =
                    match Document::open_with_password(item.bytes.to_vec(), &item.password, limits)
                    {
                        Ok(d) => Arc::new(d),
                        Err(err) => {
                            self.merge_queue = items;
                            return Err(err);
                        }
                    };
                let add_n = item
                    .pages
                    .as_ref()
                    .map_or_else(|| doc.page_count(), Vec::len);
                running_pages = running_pages.saturating_add(add_n);
                if running_pages > limits.max_pages {
                    self.merge_queue = items;
                    return Err(Error::BudgetExceeded(format!(
                        "merged page count exceeds max_pages ({})",
                        limits.max_pages
                    )));
                }
                staged.push(AtomicInsertSource::Pdf {
                    label: item.label.clone(),
                    doc,
                    pages: item.pages.clone(),
                });
            } else {
                if item.pages.is_some() {
                    self.merge_queue = items;
                    return Err(Error::InvalidPdf(
                        "page range selection is only supported for PDF files".to_string(),
                    ));
                }
                running_pages = running_pages.saturating_add(1);
                if running_pages > limits.max_pages {
                    self.merge_queue = items;
                    return Err(Error::BudgetExceeded(format!(
                        "merged page count exceeds max_pages ({})",
                        limits.max_pages
                    )));
                }
                staged.push(AtomicInsertSource::Image {
                    label: item.label.clone(),
                    bytes: Arc::clone(&item.bytes),
                    page_size: PageSize::A4,
                    margin_pt: 0.0,
                });
            }
        }

        let insert_at = at.min(self.edit.page_count());
        match self.edit.insert_sources_atomic(insert_at, staged) {
            Ok(added) => {
                for item in items {
                    if let Some(p) = item.source_path {
                        self.record_contributing_path(p);
                    }
                }
                Ok(added)
            }
            Err(err) => {
                self.merge_queue = items;
                Err(err)
            }
        }
    }

    /// Set or clear PDF `/PageLabels` starting at the first selected page (or page 0), preserving
    /// any preceding page-label ranges and maintaining the ISO 32000-1 page-0 tree invariant.
    pub fn organize_set_labels(&mut self, style_idx: i32, prefix: String) -> Result<()> {
        if style_idx == 3 {
            return self.edit.set_page_labels(Vec::new());
        }
        let style = match style_idx {
            1 => PageLabelStyle::LowerRoman,
            2 => PageLabelStyle::ArabicIndic,
            _ => PageLabelStyle::Decimal,
        };
        let start_page = self.selected_pages.iter().next().copied().unwrap_or(0);
        self.edit
            .upsert_page_label_range(PageLabelRange::new(start_page, style, prefix, 1))
    }

    /// Apply a text watermark overlay non-destructively via `EditSession`.
    pub fn organize_apply_watermark(
        &mut self,
        text: String,
        opacity: f32,
        angle_deg: i32,
        behind: bool,
        tile: bool,
    ) -> Result<()> {
        if text.trim().is_empty() {
            return Ok(());
        }
        let pages = if self.selected_pages.is_empty() {
            None
        } else {
            Some(self.selected_pages.iter().copied().collect())
        };
        self.edit
            .add_overlay(OverlayLayer::Watermark(WatermarkConfig {
                content: WatermarkContent::Text {
                    text,
                    font_size: 0.0, // Span the page.
                    color: [0.45, 0.45, 0.45],
                },
                angle_deg: angle_deg as f32,
                opacity: opacity.clamp(0.05, 1.0),
                offset_x: 0.,
                offset_y: 0.,
                scale: 1.0,
                tile,
                placement: if behind {
                    OverlayPlacement::Behind
                } else {
                    OverlayPlacement::Above
                },
                pages,
                show_on_screen: true,
                show_on_print: true,
                font_bytes: None,
            }))
    }

    /// Apply Bates numbering non-destructively via `EditSession`.
    pub fn organize_apply_bates(&mut self, prefix: String, start_number: u64) -> Result<()> {
        let pages = if self.selected_pages.is_empty() {
            None
        } else {
            Some(self.selected_pages.iter().copied().collect())
        };
        self.edit.add_overlay(OverlayLayer::Bates(BatesConfig {
            prefix,
            start_number: start_number.max(1),
            pages,
            ..Default::default()
        }))
    }

    /// Remove all non-destructive overlays staged in `EditSession`.
    pub fn organize_strip_overlays(&mut self) -> Result<()> {
        self.edit.remove_overlays(false)
    }

    /// Undo the last organizer edit. The selected pages stay selected wherever they are then.
    pub fn organize_undo(&mut self) -> bool {
        self.keep_selected(|s| s.edit.undo())
    }

    /// Redo the last undone organizer edit. The selected pages stay selected here too.
    pub fn organize_redo(&mut self) -> bool {
        self.keep_selected(|s| s.edit.redo())
    }

    /// Materialize current edited document bytes (`SaveMode::Incremental` or `SaveMode::Compact`).
    ///
    /// Does NOT clear `is_dirty()`; call `Session::mark_saved()` only after durable persistence succeeds.
    pub fn save_edited_bytes(&self, mode: SaveMode) -> Result<Vec<u8>> {
        self.edit.save_bytes(mode)
    }

    /// Materialize current edited document bytes with explicit `SaveOptions`.
    ///
    /// Does NOT clear `is_dirty()`; call `Session::mark_saved()` only after durable persistence succeeds.
    pub fn save_edited_bytes_with_options(&self, options: SaveOptions) -> Result<Vec<u8>> {
        self.edit.save_bytes_with_options(options)
    }

    /// The same, and whether something in the file could not be read to its end, so that it may
    /// hold content of other pages.
    pub fn save_edited_checked(&self, options: SaveOptions) -> Result<Written> {
        self.edit.save_checked(options)
    }

    /// Mark the current edit revision as durably saved to disk.
    pub fn mark_saved(&mut self) {
        self.edit.mark_saved();
    }

    /// Stream-export currently selected pages (or all pages if none selected) as PNG/JPEG/WebP
    /// images one page at a time into `on_page`, synchronizing the live edited document first.
    pub fn export_images_with<F>(
        &mut self,
        format: ImageFormat,
        dpi: u16,
        transparent_bg: bool,
        grayscale: bool,
        cancel: &AtomicBool,
        on_page: F,
    ) -> Result<ImageExportSummary>
    where
        F: FnMut(ExportedPageImage) -> Result<()>,
    {
        self.sync_live_document()?;
        let pages: Option<Vec<usize>> = if self.selected_pages.is_empty() {
            None
        } else {
            Some(
                self.selected_pages
                    .iter()
                    .copied()
                    .filter(|&p| p < self.doc.page_count())
                    .collect(),
            )
        };
        export_pages_to_images_with(
            &self.doc,
            pages.as_deref(),
            ImageExportOptions {
                format,
                dpi,
                transparent_bg,
                grayscale,
                ..Default::default()
            },
            cancel,
            on_page,
        )
    }

    /// Export currently selected pages (or all pages if none selected) as PNG/JPEG/WebP images,
    /// always synchronizing the live edited document snapshot first.
    pub fn export_images(
        &mut self,
        format: ImageFormat,
        dpi: u16,
        transparent_bg: bool,
        grayscale: bool,
    ) -> Result<Vec<ExportedPageImage>> {
        self.sync_live_document()?;
        let pages: Option<Vec<usize>> = if self.selected_pages.is_empty() {
            None
        } else {
            Some(
                self.selected_pages
                    .iter()
                    .copied()
                    .filter(|&p| p < self.doc.page_count())
                    .collect(),
            )
        };
        let cancel = AtomicBool::new(false);
        export_pages_to_images(
            &self.doc,
            pages.as_deref(),
            ImageExportOptions {
                format,
                dpi,
                transparent_bg,
                grayscale,
                ..Default::default()
            },
            &cancel,
        )
    }

    /// Consumers that copy raw PDF objects need the current outline in the PDF too.
    fn output_document(&self) -> Result<Arc<Document>> {
        if self.projected_titles {
            self.edit.live_document()
        } else {
            Ok(Arc::clone(&self.doc))
        }
    }

    /// Access the reader snapshot. Its outline may include edits pending serialization.
    pub fn document(&self) -> &Arc<Document> {
        &self.doc
    }

    fn screen(&self) -> &Arc<Document> {
        self.layer_view.as_ref().unwrap_or(&self.doc)
    }

    fn refresh_layers(&mut self) {
        if !self.layer_choices.is_empty() {
            let layers = self.doc.layers();
            self.layer_choices.retain(|i, (name, _)| {
                layers.get(*i).is_some_and(|g| g.name == *name && !g.locked)
            });
        }
        self.layer_view = None;
        if self.update_layers().is_err() {
            tracing::warn!("could not apply layer view settings");
        }
    }

    fn update_layers(&mut self) -> Result<()> {
        let choices = self
            .layer_choices
            .iter()
            .map(|(&i, (_, on))| (i, *on))
            .collect::<Vec<_>>();
        self.layer_view = self
            .doc
            .layer_snapshot(wathaeq_core::LayerIntent::View, &choices)?
            .map(Arc::new);
        Ok(())
    }

    fn show_layers(&self, win: &ViewerWindow) {
        let items: Vec<_> = self
            .doc
            .layers()
            .into_iter()
            .enumerate()
            .map(|(i, g)| LayerEntry {
                name: g.name.into(),
                shown: self.layer_choices.get(&i).map_or(g.visible, |(_, on)| *on),
                locked: g.locked,
            })
            .collect();
        win.global::<Layers>()
            .set_items(Rc::new(VecModel::from(items)).into());
    }

    /// Display title (metadata title or filename fallback).
    pub fn title(&self) -> &str {
        &self.title
    }

    /// The file has another name from now on. A title of its own stays.
    pub(crate) fn renamed(&mut self, name: String) {
        let own = self.doc.metadata().title.as_ref();
        if own.is_none_or(|title| title.trim().is_empty()) {
            self.title = name;
        }
    }

    /// Choose a screen palette. A negative palette id also allows artwork
    /// and scans. This never affects document, print or export options.
    pub fn set_reading_paper(&mut self, mode: i32) {
        if self.paper != mode {
            self.paper = mode;
            self.markup.stale.clear();
            self.partial_pages.clear();
        }
    }

    /// Current render options (rotation, night paper).
    pub fn render_options(&self) -> RenderOptions {
        self.options
    }

    /// Currently selected page index, if any.
    pub fn selection_page(&self) -> Option<usize> {
        self.selection.map(|s| s.from.0)
    }

    /// Update view-only rotation (`0`, `90`, `180`, `270`), clearing cached bitmaps and partial flags.
    pub fn set_rotation(&mut self, rotation: u16) {
        let norm = rotation % 360;
        if self.options.rotation != norm {
            self.options.rotation = norm;
            self.markup.stale.clear();
            self.page_cache.clear();
            self.thumb_cache.clear();
            self.partial_pages.clear();
        }
    }

    /// Toggle night-reading paper inversion, clearing cached bitmaps and partial flags.
    pub fn set_invert_paper(&mut self, invert: bool) {
        if self.options.invert_paper != invert {
            self.options.invert_paper = invert;
            self.markup.stale.clear();
            self.page_cache.clear();
            self.thumb_cache.clear();
            self.partial_pages.clear();
        }
    }

    /// Compute cumulative page metrics in points (accounting for current view rotation).
    pub fn page_metrics(&self) -> Vec<PageMetrics> {
        let swap = matches!(self.options.rotation, 90 | 270);
        let mut out = Vec::with_capacity(self.doc.page_count());
        for p in self.doc.pages() {
            let (w, h) = if swap {
                (p.height, p.width)
            } else {
                (p.width, p.height)
            };
            out.push(PageMetrics { w, h, offset: 0.0 });
        }
        self.rows.lay_out(&mut out);
        out
    }

    /// Widest rotated row of pages across the document (for mixed-width fit & horizontal
    /// panning). Two pages meet in the middle, so a row is as wide as twice the widest page.
    pub fn max_page_width(&self) -> f32 {
        let widest = self
            .page_metrics()
            .iter()
            .map(|m| m.w)
            .fold(1.0f32, f32::max);
        if self.rows.two {
            widest * 2.0
        } else {
            widest
        }
    }

    /// Clamp a requested render scale strictly downward so the resulting RGBA bitmap fits
    /// inside its cache budget with zero risk of round-up eviction loops.
    fn fit_scale_to_cache(&self, page: usize, requested: f32, thumbnail: bool) -> f32 {
        let budget = if thumbnail {
            self.thumb_cache.budget
        } else {
            self.page_cache.budget
        };
        let Ok(info) = self.doc.page_info(page) else {
            return requested;
        };
        let swap = matches!(self.options.rotation, 90 | 270);
        let (bw, bh) = if swap {
            (info.height as f64, info.width as f64)
        } else {
            (info.width as f64, info.height as f64)
        };
        // Keep a 5% rounding margin below budget (and half page-cache so two visible pages coexist).
        let entry_cap_bytes = if thumbnail {
            (budget * 19) / 20
        } else {
            ((budget / 2) * 19) / 20
        };
        let max_px = (entry_cap_bytes / 4).max(1) as f64;
        let area = (bw * bh).max(1.0);
        let max_scale = (max_px / area).sqrt() as f32;
        requested.min(max_scale).max(0.015625)
    }

    /// Synchronous raster adapter for headless tests and custom hosts.
    pub fn raster_sync(&mut self, page: usize, scale: f32, thumbnail: bool) -> Option<Image> {
        let bounded_scale = self.fit_scale_to_cache(page, scale, thumbnail);
        let mut key = RenderKey::new(page, bounded_scale, thumbnail, self.options);
        key.paper = self.paper;
        let pinned = self.visible_pages.clone();
        let cache = if thumbnail {
            &mut self.thumb_cache
        } else {
            &mut self.page_cache
        };
        if let Some((pixels, partial)) = cache.get(key) {
            if !thumbnail {
                self.partial_pages.insert(page, partial);
            }
            return Some(Image::from_rgba8(pixels));
        }

        let cancel = AtomicBool::new(false);
        let render_cache = RenderCache::new();
        let (pixels, partial) = paper::render(
            self.layer_view.as_ref().unwrap_or(&self.doc),
            key,
            self.options,
            &cancel,
            &render_cache,
        )
        .ok()?;
        cache.insert(key, pixels.clone(), partial, &pinned);
        if !thumbnail {
            self.partial_pages.insert(page, partial);
        }
        Some(Image::from_rgba8(pixels))
    }

    /// True if any currently visible page rendered partially (content omitted).
    pub fn any_visible_partial(&self) -> bool {
        self.visible_pages
            .iter()
            .any(|p| self.partial_pages.get(p).copied().unwrap_or(false))
    }

    /// Update pointer selection on `page` at `(vx, vy)` in *rotated view* page points.
    pub fn select(&mut self, page: usize, vx: f32, vy: f32, extend: bool) {
        if !extend {
            // Always clear prior selection/anchor immediately so clicking a textless page
            // never leaves stale highlights or clipboard text from another page active.
            self.selection = None;
            self.selection_anchor = None;
        }
        let Ok(info) = self.doc.page_info(page) else {
            return;
        };
        let (x, y) = view_to_page(info, self.options.rotation, vx, vy);
        let Ok(pt) = self.selection_text(page) else {
            return;
        };
        let byte = match pt.hit(x, y) {
            Some(caret) => caret.byte,
            // A page without text can still lie between the two ends.
            None if extend => 0,
            None => return,
        };
        let here = (page, byte);
        match self.selection_anchor.filter(|_| extend) {
            Some(anchor) => {
                self.selection = (anchor != here).then(|| selection::Span {
                    from: anchor.min(here),
                    to: anchor.max(here),
                });
            }
            None => {
                self.selection_anchor = Some(here);
                self.selection = None;
            }
        }
    }

    /// Select all text on `page` (for `Ctrl+A`), or of the document when that page is selected
    /// already or has no text.
    pub fn select_all(&mut self, page: usize) {
        let more = self.doc.page_count() > 1;
        if more && (self.is_whole_page(page) || !self.has_text(page)) {
            self.select_document();
            return;
        }
        let Ok(pt) = self.selection_text(page) else {
            self.selection = None;
            self.selection_anchor = None;
            return;
        };
        if !pt.text.is_empty() {
            self.selection_anchor = Some((page, 0));
            self.selection = Some(selection::Span {
                from: (page, 0),
                to: (page, pt.text.len()),
            });
        } else {
            self.selection = None;
            self.selection_anchor = None;
        }
    }

    /// Run or step through Arabic-aware search matches, returning `(page_index, rotated_y_offset, status)`.
    pub fn find(&mut self, query: &str, backward: bool, rtl: bool) -> (i32, f32, String) {
        if query != self.last_query {
            self.last_query = query.to_string();
            let cancel = AtomicBool::new(false);
            let order: Vec<usize> = (0..self.doc.page_count()).collect();
            let (matches, capped) = self
                .doc
                .search_cancellable_with_cap(query, &order, &cancel)
                .unwrap_or_default();
            self.matches = matches;
            self.matches_capped = capped;
            self.active_match = None;
        }
        self.step_match(backward, rtl)
    }

    fn step_match(&mut self, backward: bool, rtl: bool) -> (i32, f32, String) {
        if self.matches.is_empty() {
            return (-1, 0.0, self.format_search_status(rtl));
        }

        let len = self.matches.len();
        let next = match self.active_match {
            None => {
                if backward {
                    len - 1
                } else {
                    0
                }
            }
            Some(cur) => {
                if backward {
                    if cur == 0 {
                        len - 1
                    } else {
                        cur - 1
                    }
                } else {
                    (cur + 1) % len
                }
            }
        };
        self.select_match(next, rtl)
    }

    fn select_match(&mut self, next: usize, rtl: bool) -> (i32, f32, String) {
        self.active_match = Some(next);
        let m = self.matches[next];
        let y = self
            .doc
            .page_info(m.page)
            .ok()
            .and_then(|info| {
                let pt = self.doc.page_text(m.page).ok()?;
                let r = *pt.selection_rects(m.start..m.end).first()?;
                Some(page_rect_to_view(info, self.options.rotation, r).y)
            })
            .unwrap_or(0.0);
        let status = self.format_search_status(rtl);
        (m.page as i32, y, status)
    }

    /// Format current search match status in EN or AR (for runtime language switches).
    pub fn format_search_status(&self, rtl: bool) -> String {
        if self.last_query.trim().is_empty() {
            return String::new();
        }
        let mut found = self.format_matches(rtl);
        if let Some(more) = self
            .matches
            .is_empty()
            .then(|| self.may_be_missed(rtl))
            .flatten()
        {
            found = format!("{found} · {more}");
        }
        // Only pages that were searched are asked, so nothing is read here.
        let known = AtomicBool::new(true);
        if self.matches.is_empty()
            && (0..self.doc.page_count()).any(|page| {
                self.doc
                    .page_text_cancellable(page, &known)
                    .is_ok_and(wathaeq_render::ocr::scanned)
            })
        {
            found.push_str(if rtl {
                " · صفحات ممسوحة. اختر التعرّف على النص من الأوامر"
            } else {
                " · Scanned pages. Try Recognize text in scanned pages (OCR) in commands"
            });
        }
        let unread = (0..self.doc.page_count()).any(|page| {
            let text = self.doc.page_text_cancellable(page, &known);
            text.is_ok_and(|t| t.unknown_letters || t.truncated)
        });
        match (unread, rtl) {
            (false, _) => found,
            (true, false) => format!("{found} · some text could not be read"),
            (true, true) => format!("{found} · تعذّرت قراءة بعض النص"),
        }
    }

    fn format_matches(&self, rtl: bool) -> String {
        if self.matches.is_empty() {
            return if rtl {
                "لا توجد نتائج".to_string()
            } else {
                "No matches".to_string()
            };
        }
        let idx = self.active_match.unwrap_or(0) + 1;
        let len = self.matches.len();
        let suffix = if self.matches_capped { "+" } else { "" };
        if rtl {
            format!("النتيجة {idx} من {len}{suffix}")
        } else {
            format!("Match {idx} of {len}{suffix}")
        }
    }

    /// Return all highlight rectangles (search matches + text selection) in *rotated view* points.
    ///
    /// Returns immediately without extracting text when neither search nor selection targets `page`.
    pub fn highlights_for_page(&self, page: usize) -> Vec<HighlightBox> {
        let has_match = self.matches.iter().any(|m| m.page == page);
        let has_selection = self.selection.is_some_and(|s| s.pages().contains(&page));
        if !has_match && !has_selection {
            return Vec::new();
        }
        let Ok(info) = self.doc.page_info(page) else {
            return Vec::new();
        };
        let Ok(pt) = self.selection_text(page) else {
            return Vec::new();
        };
        let mut out = Vec::new();

        for (idx, m) in self.matches.iter().enumerate() {
            if m.page == page {
                let active = self.active_match == Some(idx);
                for r in pt.selection_rects(m.start..m.end) {
                    let vr = page_rect_to_view(info, self.options.rotation, r);
                    out.push(HighlightBox {
                        x: vr.x,
                        y: vr.y,
                        w: vr.w,
                        h: vr.h,
                        active,
                    });
                }
            }
        }

        let selected = self.selection.map(|s| s.shown(&self.doc, page, &pt));
        for range in selected.into_iter().flatten() {
            for r in pt.selection_rects(range) {
                let vr = page_rect_to_view(info, self.options.rotation, r);
                out.push(HighlightBox {
                    x: vr.x,
                    y: vr.y,
                    w: vr.w,
                    h: vr.h,
                    active: false,
                });
            }
        }

        out
    }

    /// Resolve a user click on `page` at `(vx, vy)` in *rotated view* points into an internal jump
    /// or classified external URI.
    pub fn activate(&self, page: usize, vx: f32, vy: f32) -> Option<ActivatedTarget> {
        let info = self.doc.page_info(page).ok()?;
        let (x, y) = view_to_page(info, self.options.rotation, vx, vy);
        let link = self.doc.link_at(page, x, y).ok()??;
        let target = Self::target(&link.target);
        if target.is_none() {
            tracing::warn!("blocked unsafe PDF link click");
        }
        target
    }

    /// Where a link leads, if it may be followed.
    fn target(target: &LinkTarget) -> Option<ActivatedTarget> {
        match target {
            LinkTarget::InternalPage(page) => Some(ActivatedTarget::JumpPage(*page)),
            LinkTarget::ExternalUri(uri) => {
                let allowed = matches!(classify_link(uri), LinkClass::Allowed { .. });
                allowed.then(|| ActivatedTarget::ExternalUri(uri.clone()))
            }
            LinkTarget::Blocked(_) => None,
        }
    }

    /// Persistent localized truncation notice when the document hit page/object budgets.
    pub fn truncation_notice(&self, rtl: bool) -> String {
        if !self.doc.truncated() {
            return String::new();
        }
        let shown = self.doc.page_count();
        let total = self.doc.total_pages();
        if total > shown {
            if rtl {
                format!("بلغ العرض حدّ الأمان. الصفحات المعروضة: {shown} من {total}.")
            } else {
                format!("Safety limit reached. Pages shown: {shown} of {total}.")
            }
        } else if rtl {
            "بلغ فحص المستند حدّ الأمان.".to_string()
        } else {
            "Document inspection reached the safety limit.".to_string()
        }
    }

    /// Localized footer summary string.
    pub fn footer_meta(&self, rtl: bool) -> String {
        let shown = self.doc.page_count();
        let total = self.doc.total_pages();
        let ver = &self.doc.metadata().pdf_version;
        if total > shown {
            if rtl {
                format!("PDF {ver} · الصفحات المعروضة: {shown} من {total}")
            } else {
                format!("PDF {ver} · {shown}/{total} pages (limit reached)")
            }
        } else {
            format!(
                "PDF {ver} · {}",
                crate::plural::format_page_count(shown, rtl)
            )
        }
    }

    /// Toggle collapse/expand state of a bookmark entry and return the updated visible outline rows.
    pub fn toggle_outline_node(&mut self, index: usize) -> Vec<OutlineEntry> {
        if !self.collapsed_outline.remove(&index) {
            self.collapsed_outline.insert(index);
        }
        self.visible_outline()
    }

    /// Build the visible outline rows honoring collapsed ancestor branches.
    pub fn visible_outline(&self) -> Vec<OutlineEntry> {
        let mut out = Vec::new();
        let mut skip_deeper_than: Option<usize> = None;
        for (idx, item) in self.doc.outline().iter().enumerate() {
            if let Some(d) = skip_deeper_than {
                if item.depth > d {
                    continue;
                }
                skip_deeper_than = None;
            }
            let expanded = !self.collapsed_outline.contains(&idx);
            if item.has_children && !expanded {
                skip_deeper_than = Some(item.depth);
            }
            out.push(OutlineEntry {
                title: item.title.clone().into(),
                page: item.page.map(|p| p as i32).unwrap_or(-1),
                depth: item.depth as i32,
                has_children: item.has_children,
                expanded,
                index: idx as i32,
            });
        }
        out
    }

    /// Security visual state for the toolbar shield:
    /// - `0`: Clean / complete inspection / no scripts / no unverified signatures (green ✓)
    /// - `1`: Unverified signatures present OR incomplete/truncated inspection (amber ○ — NEVER green ✓)
    /// - `2`: Alert (neutralized active content, weak cipher, a signature that does not hold, or
    ///   one with a partial range that was not checked — coral ⚠)
    pub fn security_state(&self) -> i32 {
        let r = self.doc.security_report();
        // A signature on an earlier version covers only a part of the file and can still hold.
        #[cfg(not(target_arch = "wasm32"))]
        let checked = self.signature_tally();
        #[cfg(target_arch = "wasm32")]
        let checked: Option<Tally> = None;
        let (bad_sig, any_unverified_sig) = match checked {
            Some(t) => (t.invalid > 0, t.valid < t.total),
            None => (
                r.signatures.iter().any(|s| !s.covers_whole_document),
                r.signatures.iter().any(|s| !s.verified),
            ),
        };
        if r.has_neutralized_active_content() || r.encryption.weak_cipher || bad_sig {
            2
        } else if any_unverified_sig || r.truncated {
            1
        } else {
            0
        }
    }

    /// Build localized security badge label and detailed summary from `Document::security_report`.
    ///
    /// Never displays unverified signatures or incomplete/truncated inspections as verified/clean.
    pub fn security_display(&self, rtl: bool) -> (bool, String, String) {
        let r = self.doc.security_report();
        let state = self.security_state();
        let alert = state == 2;
        #[cfg(not(target_arch = "wasm32"))]
        let checked = self.signature_tally();
        #[cfg(target_arch = "wasm32")]
        let checked: Option<Tally> = None;
        let label = if r.has_neutralized_active_content() {
            let count = r.javascript_count.max(r.blocked_actions.len());
            crate::plural::format_blocked_actions(count, rtl)
        } else if r.encryption.weak_cipher {
            if rtl {
                "تشفير قديم ضعيف".to_string()
            } else {
                "Legacy weak encryption".to_string()
            }
        } else if let Some(t) = checked.as_ref().filter(|t| t.invalid > 0) {
            if rtl {
                format!("توقيعات غير صالحة ({})", t.invalid)
            } else {
                format!("Signatures that are not valid ({})", t.invalid)
            }
        } else if let Some(t) = checked
            .as_ref()
            .filter(|t| t.valid == t.total && !r.truncated)
        {
            if rtl {
                format!("توقيعات صالحة ({})", t.valid)
            } else {
                format!("Valid signatures ({})", t.valid)
            }
        } else if !r.signatures.is_empty() {
            if rtl {
                format!("توقيعات غير متحققة ({})", r.signatures.len())
            } else {
                format!("Unverified signatures ({})", r.signatures.len())
            }
        } else if r.truncated {
            if rtl {
                "فحص غير مكتمل".to_string()
            } else {
                "Scan incomplete".to_string()
            }
        } else if rtl {
            "محمي · بدون نصوص برمجية".to_string()
        } else {
            "Protected · No scripts".to_string()
        };

        let enc_line = if r.encryption.encrypted {
            let cipher = r.encryption.cipher.as_deref().unwrap_or("Encrypted");
            if rtl {
                format!("\nالتشفير: {cipher}")
            } else {
                format!("\nEncryption: {cipher}")
            }
        } else {
            String::new()
        };

        let signatures = match (&checked, rtl) {
            (Some(t), true) => format!(
                "التوقيعات: {}، منها صالحة: {}، وغير صالحة: {}",
                t.total, t.valid, t.invalid
            ),
            (Some(t), false) => format!(
                "Signatures: {}, valid: {}, not valid: {}",
                t.total, t.valid, t.invalid
            ),
            (None, true) => format!("توقيعات غير متحققة: {}", r.signatures.len()),
            (None, false) => format!("Unverified signatures: {}", r.signatures.len()),
        };

        let summary = if rtl {
            format!(
                "إصدار PDF {}{enc_line}\nنصوص جافاسكربت محظورة: {}\nإجراءات محظورة: {}\n{signatures}\nالمرفقات: {}",
                self.doc.metadata().pdf_version,
                r.javascript_count,
                r.blocked_actions.len(),
                r.embedded_files
            )
        } else {
            format!(
                "PDF {}{enc_line}\nJavaScript blocked: {}\nBlocked actions: {}\n{signatures}\nEmbedded files: {}",
                self.doc.metadata().pdf_version,
                r.javascript_count,
                r.blocked_actions.len(),
                r.embedded_files
            )
        };

        (alert, label, summary)
    }

    /// Test-only helper exposing cache byte usage to verify LRU bounds.
    #[cfg(any(test, feature = "test-probe"))]
    pub fn page_cache_stats(&self) -> (usize, usize) {
        (self.page_cache.used_bytes(), self.page_cache.len())
    }
}

/// Transform rotated view-space page point `(vx, vy)` back into unrotated page points `(px, py)`.
pub fn view_to_page(info: PageInfo, rotation: u16, vx: f32, vy: f32) -> (f32, f32) {
    match rotation % 360 {
        90 => (vy, info.height - vx),
        180 => (info.width - vx, info.height - vy),
        270 => (info.width - vy, vx),
        _ => (vx, vy),
    }
}

/// Transform an unrotated page-space rectangle into rotated view-space coordinates.
pub fn page_rect_to_view(info: PageInfo, rotation: u16, r: Rect) -> Rect {
    match rotation % 360 {
        90 => Rect {
            x: (info.height - (r.y + r.h)).max(0.0),
            y: r.x.max(0.0),
            w: r.h,
            h: r.w,
        },
        180 => Rect {
            x: (info.width - (r.x + r.w)).max(0.0),
            y: (info.height - (r.y + r.h)).max(0.0),
            w: r.w,
            h: r.h,
        },
        270 => Rect {
            x: r.y.max(0.0),
            y: (info.width - (r.x + r.w)).max(0.0),
            w: r.h,
            h: r.w,
        },
        _ => r,
    }
}

/// Determine visible pages and dominant current page using half-open overlap excluding inter-page gaps,
/// so jumping cleanly to the top of page `N` never sticks on page `N - 1`.
pub fn compute_visible_pages(
    metrics: &[PageMetrics],
    view_top: f32,
    view_h: f32,
    scale: f32,
    gap: f32,
) -> (Vec<usize>, Option<usize>) {
    visible_in_rows(
        metrics,
        layout::Rows::default(),
        view_top,
        view_h,
        scale,
        gap,
    )
}

fn visible_in_rows(
    metrics: &[PageMetrics],
    rows: layout::Rows,
    view_top: f32,
    view_h: f32,
    scale: f32,
    gap: f32,
) -> (Vec<usize>, Option<usize>) {
    let view_bottom = view_top + view_h.max(1.0);
    let mut visible = Vec::new();
    let mut best: Option<(usize, f32)> = None;

    for (idx, m) in metrics.iter().enumerate() {
        let row_top = m.offset * scale + (rows.of(idx) as f32) * gap;
        let sheet_top = row_top + gap * 0.5;
        let sheet_bottom = sheet_top + m.h * scale;
        let overlap = sheet_bottom.min(view_bottom) - sheet_top.max(view_top);
        if overlap > 0.5 {
            visible.push(idx);
            if best.is_none_or(|(_, best_ov)| overlap > best_ov) {
                best = Some((idx, overlap));
            }
        }
    }

    (visible, best.map(|(i, _)| i))
}

/// Action returned when clicking an interactive element in the viewer.
#[derive(Clone, PartialEq, Eq)]
pub enum ActivatedTarget {
    /// Jump to zero-based internal page.
    JumpPage(usize),
    /// Emit classified external URI to the host (`Bareed` or standalone app).
    ExternalUri(String),
}

impl fmt::Debug for ActivatedTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::JumpPage(p) => f.debug_tuple("JumpPage").field(p).finish(),
            Self::ExternalUri(u) => f.debug_tuple("ExternalUri").field(&u.len()).finish(),
        }
    }
}

fn rendered_to_pixels(r: &Rendered) -> Pixels {
    SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&r.rgba, r.width, r.height)
}

/// The viewer's existing commands, as the command field lists them:
/// (name for `WathaeqViewer.run-command`, English, Arabic, shortcut, organize-only).
/// A command's id in the command field is its index here.
const COMMANDS: &[(&str, &str, &str, &str, bool)] = &[
    (
        "find",
        "Find in document",
        "بحث في المستند",
        "Ctrl+F",
        false,
    ),
    ("find-next", "Next match", "النتيجة التالية", "", false),
    (
        "find-previous",
        "Previous match",
        "النتيجة السابقة",
        "",
        false,
    ),
    (
        "copy",
        "Copy selected text",
        "نسخ النص المحدد",
        "Ctrl+C",
        false,
    ),
    ("select-all", "Select all", "تحديد الكل", "Ctrl+A", false),
    (
        "select-document",
        "Select the text of all pages",
        "تحديد نص كل الصفحات",
        "",
        false,
    ),
    ("next-page", "Next page", "الصفحة التالية", "PgDn", false),
    (
        "previous-page",
        "Previous page",
        "الصفحة السابقة",
        "PgUp",
        false,
    ),
    ("first-page", "First page", "الصفحة الأولى", "Home", false),
    ("last-page", "Last page", "الصفحة الأخيرة", "End", false),
    (
        "go-to-page",
        "Go to page",
        "الانتقال إلى صفحة",
        "Ctrl+G",
        false,
    ),
    (
        "go-back",
        "Back to where you were",
        "الرجوع إلى حيث كنت",
        "Alt+Left",
        false,
    ),
    (
        "go-forward",
        "Forward again",
        "التقدم مرة أخرى",
        "Alt+Right",
        false,
    ),
    ("zoom-in", "Zoom in", "تكبير العرض", "Ctrl+=", false),
    ("zoom-area", "Zoom to area", "تكبير منطقة", "", false),
    ("magnifier", "Magnifier", "عدسة مكبرة", "", false),
    (
        "measure",
        "Measure on a page",
        "القياس على الصفحة",
        "",
        false,
    ),
    ("insert-text", "Insert text", "إدراج نص", "", false),
    ("replace-text", "Replace text", "استبدال نص", "", false),
    ("squiggly", "Wavy underline", "تسطير متموج", "", false),
    ("zoom-out", "Zoom out", "تصغير العرض", "Ctrl+-", false),
    ("fit-width", "Fit width", "ملاءمة العرض", "Ctrl+0", false),
    (
        "new-blank",
        "New Blank PDF…",
        "ملف PDF فارغ جديد…",
        "Ctrl+N",
        false,
    ),
    (
        "new-pictures",
        "New PDF from Pictures…",
        "ملف PDF جديد من صور…",
        "",
        false,
    ),
    ("open", "Open a file", "فتح ملف", "Ctrl+O", false),
    (
        "close-tab",
        "Close this file",
        "إغلاق هذا الملف",
        "Ctrl+W",
        false,
    ),
    (
        "next-tab",
        "Next open file",
        "الملف المفتوح التالي",
        "Ctrl+Tab",
        false,
    ),
    (
        "previous-tab",
        "Previous open file",
        "الملف المفتوح السابق",
        "Ctrl+Shift+Tab",
        false,
    ),
    (
        "external-tabs",
        "Open files in new tabs",
        "فتح الملفات في علامات تبويب جديدة",
        "",
        false,
    ),
    (
        "external-windows",
        "Open files in separate windows",
        "فتح الملفات في نوافذ منفصلة",
        "",
        false,
    ),
    (
        "reopen-tabs",
        "Open these files next time, or stop",
        "فتح هذه الملفات في المرة القادمة أو إيقاف ذلك",
        "",
        false,
    ),
    (
        "fit-page",
        "Fit whole page",
        "ملاءمة الصفحة كاملة",
        "Ctrl+9",
        false,
    ),
    (
        "two-pages",
        "Two pages side by side",
        "صفحتان متجاورتان",
        "Ctrl+2",
        false,
    ),
    (
        "rotate-cw",
        "Rotate view clockwise",
        "تدوير العرض مع عقارب الساعة",
        "Ctrl+R",
        false,
    ),
    (
        "rotate-ccw",
        "Rotate view counter-clockwise",
        "تدوير العرض عكس عقارب الساعة",
        "Ctrl+Shift+R",
        false,
    ),
    ("single-page", "Single page", "صفحة واحدة", "", false),
    ("sidebar", "Sidebar", "الشريط الجانبي", "", false),
    ("thumbnails", "Page thumbnails", "مصغرات الصفحات", "", false),
    ("outline", "Outline", "الفهرس", "", false),
    (
        "edit-content",
        "Edit page content",
        "تحرير محتوى الصفحة",
        "",
        false,
    ),
    ("speech-play", "Read aloud", "القراءة بصوت عالٍ", "F8", false),
    (
        "speech-stop",
        "Stop reading aloud",
        "إيقاف القراءة بصوت عالٍ",
        "Shift+F8",
        false,
    ),
    ("edit-links", "Edit links", "تحرير الروابط", "", false),
    ("add-title", "Add a title", "إضافة عنوان", "", false),
    (
        "attachments",
        "Attached files",
        "الملفات المرفقة",
        "",
        false,
    ),
    ("signatures", "Signatures", "التوقيعات", "", false),
    ("reader", "Reader mode", "وضع القراءة", "", false),
    ("organize", "Organize mode", "وضع التنظيم", "", false),
    (
        "comments",
        "Show or hide comments",
        "إظهار التعليقات أو إخفاؤها",
        "",
        false,
    ),
    ("highlight", "Highlight", "تظليل", "Ctrl+Shift+H", false),
    ("underline", "Underline", "تسطير", "Ctrl+Shift+U", false),
    (
        "strike",
        "Strikethrough",
        "يتوسطه خط",
        "Ctrl+Shift+X",
        false,
    ),
    (
        "note",
        "Add a note to this page",
        "إضافة ملاحظة إلى هذه الصفحة",
        "Ctrl+Shift+M",
        false,
    ),
    (
        "text",
        "Type text on this page",
        "كتابة نص على هذه الصفحة",
        "",
        false,
    ),
    (
        "sign",
        "Sign with a picture of your signature",
        "التوقيع بصورة توقيعك",
        "",
        false,
    ),
    (
        "security",
        "Document protection details",
        "تفاصيل حماية المستند",
        "",
        false,
    ),
    (
        "properties",
        "Document Properties",
        "خصائص المستند",
        "Ctrl+D",
        false,
    ),
    (
        "contents-copy",
        "Contents page and bookmarks",
        "صفحة المحتويات والإشارات المرجعية",
        "",
        false,
    ),
    (
        "batch-actions",
        "Batch actions",
        "معالجة ملفات متعددة",
        "",
        false,
    ),
    (
        "accessibility",
        "Check and repair accessibility",
        "فحص إمكانية الوصول وإصلاحها",
        "",
        false,
    ),
    ("password", "File password", "كلمة مرور للملف", "", false),
    ("redact", "Black out for good", "حجب نهائي", "", false),
    (
        "compare",
        "Compare with another file",
        "مقارنة بملف آخر",
        "",
        false,
    ),
    ("theme", "Switch appearance", "تبديل المظهر", "", false),
    ("language", "Switch language", "تبديل اللغة", "", false),
    ("save", "Save", "حفظ", "Ctrl+S", false),
    ("save-as", "Save As", "حفظ باسم", "Ctrl+Shift+S", false),
    ("undo", "Undo", "تراجع", "Ctrl+Z", false),
    ("redo", "Redo", "إعادة", "Ctrl+Y", false),
    (
        "print",
        "Print or save as PDF…",
        "طباعة أو حفظ بصيغة PDF…",
        "Ctrl+P",
        false,
    ),
    (
        "reflow",
        "Read in one column (reflow)",
        "قراءة في عمود واحد",
        "",
        false,
    ),
    (
        "paper-size",
        "Paper size and margins",
        "حجم الورق والهوامش",
        "",
        false,
    ),
    (
        "folder-search",
        "Search in many files",
        "البحث في عدة ملفات",
        "",
        false,
    ),
    ("inspector", "Inspector", "لوحة الخصائص", "", true),
    (
        "page-numbers",
        "Page numbers, headers and footers",
        "أرقام الصفحات والترويسات والتذييلات",
        "",
        false,
    ),
    (
        "split",
        "Extract pages or split the file",
        "استخراج صفحات أو تقسيم الملف",
        "",
        false,
    ),
    (
        "sanitize",
        "Remove Hidden Information…",
        "إزالة المعلومات المخفية…",
        "",
        false,
    ),
    (
        "office",
        "Export to Word, Excel or PowerPoint",
        "تصدير إلى وورد أو إكسل أو باوربوينت",
        "",
        false,
    ),
    (
        "archive",
        "Check or save PDF/A",
        "فحص أو حفظ ملف PDF/A",
        "",
        false,
    ),
    (
        "recipients",
        "Protect a copy with certificates",
        "حماية النسخة بشهادات المستلمين",
        "",
        false,
    ),
    (
        "smaller",
        "Make a smaller copy",
        "إنشاء نسخة أصغر",
        "",
        false,
    ),
    (
        "ocr",
        "Recognize text in scanned pages (OCR)",
        "التعرّف على النص في الصفحات الممسوحة (OCR)",
        "",
        false,
    ),
    (
        "flatten",
        "Flatten comments and forms",
        "تثبيت التعليقات وحقول النماذج",
        "",
        false,
    ),
    ("save-mode", "Compact save", "حفظ مضغوط", "", true),
    (
        "rotate-pages-cw",
        "Rotate selected pages 90° clockwise",
        "تدوير الصفحات المحددة يمينًا 90°",
        "",
        true,
    ),
    (
        "rotate-pages-ccw",
        "Rotate selected pages 90° counter-clockwise",
        "تدوير الصفحات المحددة يسارًا 90°",
        "",
        true,
    ),
    (
        "move-earlier",
        "Move selected pages earlier",
        "نقل الصفحات المحددة إلى موضع أسبق",
        "",
        true,
    ),
    (
        "move-later",
        "Move selected pages later",
        "نقل الصفحات المحددة إلى موضع لاحق",
        "",
        true,
    ),
    (
        "duplicate-pages",
        "Duplicate selected pages",
        "تكرار الصفحات المحددة",
        "",
        true,
    ),
    (
        "reverse-pages",
        "Reverse page order",
        "عكس ترتيب الصفحات",
        "",
        true,
    ),
    (
        "replace-pages",
        "Replace selected pages",
        "استبدال الصفحات المحددة",
        "",
        true,
    ),
    (
        "insert-blank",
        "Insert a blank page",
        "إدراج صفحة فارغة",
        "",
        true,
    ),
    (
        "delete-pages",
        "Delete selected pages",
        "حذف الصفحات المحددة",
        "",
        true,
    ),
    (
        "check-updates",
        "Check for updates",
        "التحقق من وجود تحديثات",
        "",
        false,
    ),
    (
        "present",
        "Full screen presentation",
        "عرض بملء الشاشة",
        "F5",
        false,
    ),
    ("layers", "Layers", "الطبقات", "", false),
    ("about", "About Wathaeq", "حول وثائق", "", false),
    (
        "books",
        "Export EPUB, CBZ, Markdown, text or HTML",
        "تصدير إلى EPUB أو CBZ أو Markdown أو نص أو HTML",
        "",
        false,
    ),
];

/// This app in the Maktab suite.
const APP: maktab_kit::App = maktab_kit::App::Wathaeq;

/// The command field's id of its first row: find the typed text in the document.
pub const FIND_QUERY: i32 = -1;

/// The viewer's existing commands for the command field (the window's `commands`).
pub fn palette_items() -> Vec<PaletteItem> {
    COMMANDS
        .iter()
        .zip(0..)
        .map(|(&(_, en, ar, keys, _), id)| PaletteItem {
            id,
            ar: ar.into(),
            en: en.into(),
            keys: keys.into(),
        })
        .collect()
}

/// The name `WathaeqViewer.run-command` takes for the command field's `id`.
pub fn command_name(id: i32) -> Option<&'static str> {
    usize::try_from(id)
        .ok()
        .and_then(|i| COMMANDS.get(i))
        .map(|c| c.0)
}

/// The command field's rows for `query` out of `items`: an in-document search for `query` when
/// it is not empty, then the commands whose Arabic, English or shortcut text contains it.
/// Page-organizer commands only apply while `organize`, and Save and the like only when `can_save`.
pub fn palette_rows(
    items: impl IntoIterator<Item = PaletteItem>,
    query: &str,
    organize: bool,
    can_save: bool,
) -> Vec<PaletteItem> {
    let mut out = Vec::new();
    let q = query.trim();
    if !q.is_empty() {
        out.push(PaletteItem {
            id: FIND_QUERY,
            ar: format!("بحث في المستند عن «\u{2068}{q}\u{2069}»").into(),
            en: format!("Find “\u{2068}{q}\u{2069}” in the document").into(),
            keys: "Enter".into(),
        });
    }
    out.extend(items.into_iter().filter(|item| {
        let Some(&(name, _, _, _, organize_only)) =
            usize::try_from(item.id).ok().and_then(|i| COMMANDS.get(i))
        else {
            return false;
        };
        (organize || !organize_only)
            && (can_save
                || !matches!(
                    name,
                    "insert-text"
                        | "replace-text"
                        | "squiggly"
                        | "measure"
                        | "save"
                        | "save-as"
                        | "paper-size"
                        | "password"
                        | "redact"
                        | "add-title"
                        | "edit-links"
                        | "edit-content"
                        | "batch-actions"
                        | "contents-copy"
                ))
            && maktab_kit::commands::matches(query, &[&item.ar, &item.en, &item.keys])
    }));
    out
}

/// Commands about the open files, for a window with tabs.
const TAB_COMMANDS: [&str; 22] = [
    "books",
    "office",
    "archive",
    "recipients",
    "folder-search",
    "new-blank",
    "new-pictures",
    "external-tabs",
    "external-windows",
    "open",
    "close-tab",
    "next-tab",
    "previous-tab",
    "reopen-tabs",
    "save-as",
    "split",
    "sanitize",
    "smaller",
    "ocr",
    "flatten",
    "redact",
    "compare",
];

/// [`palette_rows`] over all of the viewer's commands.
pub fn palette_commands(query: &str, organize: bool, can_save: bool) -> Vec<PaletteItem> {
    palette_rows(palette_items(), query, organize, can_save)
}

/// Create an empty `ViewerWindow` with the Maktab title bar wired through Maktab-Kit: window
/// buttons, moving and resizing, Snap Layouts on Windows, the suite switcher, the command
/// field with the viewer's commands, and the signed in-app self-updater.
pub fn new_window() -> std::result::Result<ViewerWindow, slint::PlatformError> {
    let (win, _binding) = new_window_inner(update::UpdaterSetup::Production {
        active_doc_path: None,
    })?;
    Ok(win)
}

/// Create an empty `ViewerWindow` wired through the single production binding path using a
/// custom [`update::UpdateBackend`] for deterministic integration testing.
pub fn new_window_with_update_backend(
    config: maktab_kit::update::UpdateConfig,
    installed: bool,
    active_doc_path: Option<PathBuf>,
    backend: Arc<dyn update::UpdateBackend>,
) -> std::result::Result<ViewerWindow, slint::PlatformError> {
    let (win, _binding) = new_window_inner(update::UpdaterSetup::Custom {
        config: Box::new(config),
        installed,
        active_doc_path,
        backend,
    })?;
    Ok(win)
}

/// The system clipboard behind `desktop-clipboard`, and the `copy-text` callback for hosts
/// with their own. It lives as long as its window, because some systems ask for the text only
/// when it is pasted.
#[derive(Default)]
struct TextClipboard {
    #[cfg(feature = "desktop-clipboard")]
    system: RefCell<Option<arboard::Clipboard>>,
}

impl TextClipboard {
    fn put(&self, win: &ViewerWindow, text: String) {
        win.invoke_copy_text(text.as_str().into());
        #[cfg(feature = "desktop-clipboard")]
        {
            let mut guard = self.system.borrow_mut();
            if guard.is_none() {
                *guard = arboard::Clipboard::new().ok();
            }
            if let Some(cb) = guard.as_mut() {
                let _ = cb.set_text(text);
            }
        }
    }
}

fn new_window_inner(
    updater_setup: update::UpdaterSetup,
) -> std::result::Result<(ViewerWindow, Rc<update::WindowUpdaterBinding>), slint::PlatformError> {
    new_window_inner_with_spawner(updater_setup, update::default_worker_spawner())
}

fn new_window_inner_with_spawner(
    updater_setup: update::UpdaterSetup,
    spawner: update::WorkerSpawner,
) -> std::result::Result<(ViewerWindow, Rc<update::WindowUpdaterBinding>), slint::PlatformError> {
    use maktab_kit::{snap, suite, window};

    let win = ViewerWindow::new()?;
    maktab_kit::install_page_view!(win, Wathaeq, crate);
    shared::install(&win);
    win.global::<Tokens>().set_document_chrome(true);
    win.global::<Tokens>().set_accent(APP.accent());
    // A window for a single file opens no others.
    let single: Vec<PaletteItem> = palette_items()
        .into_iter()
        .filter(|item| !command_name(item.id).is_some_and(|name| TAB_COMMANDS.contains(&name)))
        .collect();
    win.set_commands(Rc::new(VecModel::from(single)).into());
    win.set_installed(suite::installed_model(APP));
    win.set_version(env!("CARGO_PKG_VERSION").into());
    let weak = win.as_weak();
    let clipboard = TextClipboard::default();
    win.on_copy_version(move || {
        if let Some(w) = weak.upgrade() {
            clipboard.put(&w, w.get_version().into());
        }
    });

    let binding = Rc::new(update::bind_window_updater_with_spawner(
        &win,
        updater_setup,
        spawner,
    ));

    let weak = win.as_weak();
    win.on_chrome(move |action| {
        if let Some(w) = weak.upgrade() {
            window::act(&w, &action);
        }
    });
    let launch_installing = Arc::clone(&binding.installing_flag);
    win.on_launch(move |index| {
        if launch_installing.load(Ordering::SeqCst) {
            return;
        }
        suite::launch(APP, index);
    });

    // The query the rows were last filtered for: the in-document search row finds it.
    let query = Rc::new(RefCell::new(slint::SharedString::new()));
    let last = Rc::clone(&query);
    win.global::<Bookmarks>()
        .on_arrows(|titles| titles.iter().any(|title| title.has_children));
    let weak = win.as_weak();
    win.on_filter_commands(move |items, text, organize, can_save| {
        *last.borrow_mut() = text.clone();
        let mut rows = palette_rows(items.iter(), &text, organize, can_save);
        // Without a file there is nothing to search in, and Return takes the first row.
        if weak.upgrade().is_some_and(|w| w.get_pages() == 0) {
            rows.retain(|row| row.id != FIND_QUERY);
        }
        Rc::new(VecModel::from(rows)).into()
    });
    let weak = win.as_weak();
    win.on_command(move |id| {
        let Some(w) = weak.upgrade() else {
            return;
        };
        if id == FIND_QUERY {
            let text = query.borrow().trim().to_string();
            w.invoke_find_text(text.into());
        } else if let Some(name) = command_name(id) {
            // Theme and language are kept for all Maktab apps, not only set in this window.
            match name {
                "theme" => shared::say_kept(&w, maktab_kit::settings::toggle_theme()),
                "language" => shared::say_kept(&w, maktab_kit::settings::toggle_language()),
                _ => w.invoke_run_command(name.into()),
            }
        }
    });
    // The question before a link opens. Help asks it too, in a window without a document.
    let weak = win.as_weak();
    win.on_confirm_link(move |uri| {
        if let Some(w) = weak.upgrade() {
            w.invoke_link(uri);
        }
    });

    snap::install(
        &win,
        snap::Hooks {
            rect: |w: &ViewerWindow| snap::ButtonRect {
                x: w.get_maximize_x(),
                y: w.get_maximize_y(),
                width: w.get_maximize_width(),
                height: w.get_maximize_height(),
            },
            state: |w: &ViewerWindow, hovered, pressed| {
                w.set_maximize_hovered(hovered);
                w.set_maximize_pressed(pressed);
            },
            toggle: |w: &ViewerWindow| w.invoke_chrome("maximize".into()),
            // Without the custom title bar the system frame owns maximize.
            covered: |w: &ViewerWindow| !w.get_custom_chrome(),
        },
    );
    Ok((win, binding))
}

/// The window for a start of the app that names no file: the document an update closed, where the
/// user was in it, or an empty window. `failed` says that some document did not come back.
pub fn window_after_update<F, S, E>(
    reopen: Option<(PathBuf, String)>,
    failed: bool,
    rtl: bool,
    limits: Limits,
    make_sinks: F,
) -> std::result::Result<ViewerWindow, slint::PlatformError>
where
    F: Fn(PathBuf, bool) -> (S, E) + 'static,
    S: Fn(Vec<u8>, bool, &[PathBuf]) -> std::result::Result<String, String> + 'static,
    E: Fn(ExportedPageImage, &ExportTarget) -> std::result::Result<String, String>
        + Send
        + Sync
        + 'static,
{
    let (win, tabs) = window_with_tabs(rtl, limits, make_sinks, |_| {})?;
    after_update(&win, &tabs, reopen, failed, None);
    Ok(win)
}

/// Ask in the bar above the page before `uri` opens. An address that may not open does nothing.
fn ask_to_open(win: &ViewerWindow, uri: &str) {
    if let LinkClass::Allowed {
        host,
        punycode_host,
        has_userinfo,
        is_ip_literal,
        ..
    } = classify_link(uri)
    {
        win.set_pending_link_host(host.into());
        win.set_pending_link_warning(punycode_host || has_userinfo || is_ip_literal);
        win.set_pending_link_url(uri.into());
    }
}

/// Bring back the files an update closed, and say when some did not come back. `last_time` are the
/// files to open again the next time. They come back too if the update lost its own list.
pub fn after_update(
    win: &ViewerWindow,
    tabs: &Rc<TabSet>,
    reopen: Option<(PathBuf, String)>,
    failed: bool,
    last_time: Option<(Vec<PathBuf>, usize)>,
) {
    // Without a window that came back, this is a start like any other.
    let mut use_last_time = true;
    let (mut gone, mut failed) = (Vec::new(), failed);
    if let Some((file, view)) = reopen {
        let left = update::read_left(file, view).unwrap_or_else(|| {
            failed = true;
            update::Left::default()
        });
        let window = left.window.clone();
        failed |= window.contains(update::TABS_LOST);
        // First the look of the pages: a file that is gone leaves an empty window with it.
        update::restore_window(win, &window);
        if !window.is_empty() {
            let next_time = window.ends_with(update::NEXT_TIME);
            tabs.set_reopen(next_time);
            use_last_time = next_time && window.contains(update::TABS_LOST);
        }
        gone = tabs.come_back(left);
        update::restore_window(win, &window);
    }
    if let Some((paths, current)) = last_time.filter(|_| failed && use_last_time) {
        tabs.restore_others(paths, current);
    }
    if failed || !gone.is_empty() {
        win.set_error_text(update::not_reopened(&gone, win.get_rtl()).into());
    }
}

/// Create an empty `ViewerWindow` wired with the Maktab title bar, signed in-app self-updater,
/// and an interactive PDF open handler (used when Wathaeq is launched with no document argument,
/// such as from the Start menu or after a Windows `maktab-setup --relaunch` update).
pub fn window_empty_editable<F, S, E>(
    rtl: bool,
    limits: Limits,
    make_sinks: F,
) -> std::result::Result<ViewerWindow, slint::PlatformError>
where
    F: Fn(PathBuf, bool) -> (S, E) + 'static,
    S: Fn(Vec<u8>, bool, &[PathBuf]) -> std::result::Result<String, String> + 'static,
    E: Fn(ExportedPageImage, &ExportTarget) -> std::result::Result<String, String>
        + Send
        + Sync
        + 'static,
{
    window_with_tabs(rtl, limits, make_sinks, |_| {}).map(|(win, _)| win)
}

/// An empty window for several files, each in a tab of its own. `remember` keeps the open files
/// and the position of the current one for the next start, or forgets them when given `None`.
pub fn window_with_tabs<F, S, E>(
    rtl: bool,
    limits: Limits,
    make_sinks: F,
    remember: impl Fn(Option<(&[PathBuf], usize)>) + 'static,
) -> std::result::Result<(ViewerWindow, Rc<TabSet>), slint::PlatformError>
where
    F: Fn(PathBuf, bool) -> (S, E) + 'static,
    S: Fn(Vec<u8>, bool, &[PathBuf]) -> std::result::Result<String, String> + 'static,
    E: Fn(ExportedPageImage, &ExportTarget) -> std::result::Result<String, String>
        + Send
        + Sync
        + 'static,
{
    let setup = update::UpdaterSetup::Production {
        active_doc_path: None,
    };
    tabbed_window(setup, rtl, limits, make_sinks, remember)
}

/// [`window_with_tabs`] with a custom [`update::UpdateBackend`] for integration tests.
#[doc(hidden)]
pub fn window_with_tabs_and_update_backend<F, S, E>(
    rtl: bool,
    limits: Limits,
    make_sinks: F,
    remember: impl Fn(Option<(&[PathBuf], usize)>) + 'static,
    config: maktab_kit::update::UpdateConfig,
    installed: bool,
    backend: Arc<dyn update::UpdateBackend>,
) -> std::result::Result<(ViewerWindow, Rc<TabSet>), slint::PlatformError>
where
    F: Fn(PathBuf, bool) -> (S, E) + 'static,
    S: Fn(Vec<u8>, bool, &[PathBuf]) -> std::result::Result<String, String> + 'static,
    E: Fn(ExportedPageImage, &ExportTarget) -> std::result::Result<String, String>
        + Send
        + Sync
        + 'static,
{
    let setup = update::UpdaterSetup::Custom {
        config: Box::new(config),
        installed,
        active_doc_path: None,
        backend,
    };
    tabbed_window(setup, rtl, limits, make_sinks, remember)
}

fn tabbed_window<F, S, E>(
    setup: update::UpdaterSetup,
    rtl: bool,
    limits: Limits,
    make_sinks: F,
    remember: impl Fn(Option<(&[PathBuf], usize)>) + 'static,
) -> std::result::Result<(ViewerWindow, Rc<TabSet>), slint::PlatformError>
where
    F: Fn(PathBuf, bool) -> (S, E) + 'static,
    S: Fn(Vec<u8>, bool, &[PathBuf]) -> std::result::Result<String, String> + 'static,
    E: Fn(ExportedPageImage, &ExportTarget) -> std::result::Result<String, String>
        + Send
        + Sync
        + 'static,
{
    let (win, binding) = new_window_inner(setup)?;
    win.set_rtl(rtl);
    win.set_sidebar_open(false);
    win.set_commands(Rc::new(VecModel::from(palette_items())).into());
    let sinks = move |path, rtl| -> (SaveSink, ExportPageSink) {
        let (save, export) = make_sinks(path, rtl);
        (Box::new(save), Arc::new(export))
    };
    let tabs = TabSet::bind(&win, binding, limits, Box::new(sinks), Box::new(remember));
    Ok((win, tabs))
}

/// Build and wire a standalone `ViewerWindow` with background worker rendering and search.
pub fn window(
    session: Session,
    rtl: bool,
) -> std::result::Result<ViewerWindow, slint::PlatformError> {
    let (win, binding) = new_window_inner(update::UpdaterSetup::Production {
        active_doc_path: None,
    })?;
    bind_session_inner(&win, session, rtl, None, None, binding)?;
    Ok(win)
}

type SaveSink = Box<dyn Fn(Vec<u8>, bool, &[PathBuf]) -> std::result::Result<String, String>>;
/// How one exported page image is to be written.
#[derive(Debug, Clone, Default)]
pub struct ExportTarget {
    /// Files that pages of this document came from. Never write over these.
    pub inputs: Vec<PathBuf>,
    /// The person chose to replace images of the same names. Otherwise pick a free name.
    pub replace: bool,
    /// Say what went wrong in Arabic. The window's language when the export starts.
    pub rtl: bool,
}

type ExportPageSink = Arc<
    dyn Fn(ExportedPageImage, &ExportTarget) -> std::result::Result<String, String> + Send + Sync,
>;
/// An export that waits for an answer: whether to replace files.
type PendingExport = Box<dyn FnOnce(bool)>;
type RefreshReader = Rc<dyn Fn(&ViewerWindow, &mut Session)>;

/// Build and wire a standalone editable `ViewerWindow` with disk save and streaming per-page image
/// export sinks (executed on a background export worker thread so large exports never block UI).
pub fn window_editable(
    session: Session,
    rtl: bool,
    on_save: impl Fn(Vec<u8>, bool, &[PathBuf]) -> std::result::Result<String, String> + 'static,
    on_export_page: impl Fn(ExportedPageImage, &ExportTarget) -> std::result::Result<String, String>
        + Send
        + Sync
        + 'static,
) -> std::result::Result<ViewerWindow, slint::PlatformError> {
    window_editable_for_file(session, rtl, None, on_save, on_export_page)
}

/// Build and wire a standalone editable `ViewerWindow`. `active_doc_path` is the file that comes
/// back after an in-app update.
pub fn window_editable_for_file(
    session: Session,
    rtl: bool,
    active_doc_path: Option<PathBuf>,
    on_save: impl Fn(Vec<u8>, bool, &[PathBuf]) -> std::result::Result<String, String> + 'static,
    on_export_page: impl Fn(ExportedPageImage, &ExportTarget) -> std::result::Result<String, String>
        + Send
        + Sync
        + 'static,
) -> std::result::Result<ViewerWindow, slint::PlatformError> {
    let (win, binding) = new_window_inner(update::UpdaterSetup::Production { active_doc_path })?;
    win.set_can_save(true);
    bind_session_inner(
        &win,
        session,
        rtl,
        Some(Box::new(on_save)),
        Some(Arc::new(on_export_page)),
        binding,
    )?;
    Ok(win)
}

/// Build and wire an editable `ViewerWindow` through the single production binding path with a
/// custom [`update::UpdateBackend`] for deterministic integration tests.
#[allow(clippy::too_many_arguments)]
pub fn window_editable_with_update_backend(
    session: Session,
    rtl: bool,
    active_doc_path: Option<PathBuf>,
    on_save: impl Fn(Vec<u8>, bool, &[PathBuf]) -> std::result::Result<String, String> + 'static,
    on_export_page: impl Fn(ExportedPageImage, &ExportTarget) -> std::result::Result<String, String>
        + Send
        + Sync
        + 'static,
    config: maktab_kit::update::UpdateConfig,
    installed: bool,
    backend: Arc<dyn update::UpdateBackend>,
) -> std::result::Result<ViewerWindow, slint::PlatformError> {
    let (win, binding) = new_window_inner(update::UpdaterSetup::Custom {
        config: Box::new(config),
        installed,
        active_doc_path,
        backend,
    })?;
    win.set_can_save(true);
    bind_session_inner(
        &win,
        session,
        rtl,
        Some(Box::new(on_save)),
        Some(Arc::new(on_export_page)),
        binding,
    )?;
    Ok(win)
}

/// Build and wire an editable `ViewerWindow` through the single production binding path with a
/// custom [`update::UpdateBackend`] and custom [`update::WorkerSpawner`] for deterministic
/// spawn-failure integration testing.
#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub fn window_editable_with_update_backend_and_spawner(
    session: Session,
    rtl: bool,
    active_doc_path: Option<PathBuf>,
    on_save: impl Fn(Vec<u8>, bool, &[PathBuf]) -> std::result::Result<String, String> + 'static,
    on_export_page: impl Fn(ExportedPageImage, &ExportTarget) -> std::result::Result<String, String>
        + Send
        + Sync
        + 'static,
    config: maktab_kit::update::UpdateConfig,
    installed: bool,
    backend: Arc<dyn update::UpdateBackend>,
    spawner: update::WorkerSpawner,
) -> std::result::Result<ViewerWindow, slint::PlatformError> {
    let (win, binding) = new_window_inner_with_spawner(
        update::UpdaterSetup::Custom {
            config: Box::new(config),
            installed,
            active_doc_path,
            backend,
        },
        spawner,
    )?;
    win.set_can_save(true);
    bind_session_inner(
        &win,
        session,
        rtl,
        Some(Box::new(on_save)),
        Some(Arc::new(on_export_page)),
        binding,
    )?;
    Ok(win)
}

/// Build a `ViewerWindow` prompting for a password before unlocking `bytes`.
pub fn window_locked(
    bytes: Vec<u8>,
    limits: Limits,
    filename: String,
    rtl: bool,
) -> std::result::Result<ViewerWindow, slint::PlatformError> {
    window_locked_inner(
        bytes,
        limits,
        filename,
        rtl,
        None,
        None,
        update::UpdaterSetup::Production {
            active_doc_path: None,
        },
    )
}

/// Build an editable `ViewerWindow` prompting for a password before unlocking `bytes`,
/// attaching `on_save` and streaming `on_export_page` sinks upon successful unlock.
pub fn window_locked_editable(
    bytes: Vec<u8>,
    limits: Limits,
    filename: String,
    rtl: bool,
    on_save: impl Fn(Vec<u8>, bool, &[PathBuf]) -> std::result::Result<String, String> + 'static,
    on_export_page: impl Fn(ExportedPageImage, &ExportTarget) -> std::result::Result<String, String>
        + Send
        + Sync
        + 'static,
) -> std::result::Result<ViewerWindow, slint::PlatformError> {
    window_locked_editable_for_file(bytes, limits, filename, rtl, None, on_save, on_export_page)
}

/// Build a password-locked editable `ViewerWindow`. `active_doc_path` is the file that comes back
/// after an in-app update.
pub fn window_locked_editable_for_file(
    bytes: Vec<u8>,
    limits: Limits,
    filename: String,
    rtl: bool,
    active_doc_path: Option<PathBuf>,
    on_save: impl Fn(Vec<u8>, bool, &[PathBuf]) -> std::result::Result<String, String> + 'static,
    on_export_page: impl Fn(ExportedPageImage, &ExportTarget) -> std::result::Result<String, String>
        + Send
        + Sync
        + 'static,
) -> std::result::Result<ViewerWindow, slint::PlatformError> {
    window_locked_inner(
        bytes,
        limits,
        filename,
        rtl,
        Some(Box::new(on_save)),
        Some(Arc::new(on_export_page)),
        update::UpdaterSetup::Production { active_doc_path },
    )
}

/// Build a password-locked editable `ViewerWindow` through the single production binding path
/// with a custom [`update::UpdateBackend`] for deterministic integration tests.
#[allow(clippy::too_many_arguments)]
pub fn window_locked_editable_with_update_backend(
    bytes: Vec<u8>,
    limits: Limits,
    filename: String,
    rtl: bool,
    active_doc_path: Option<PathBuf>,
    on_save: impl Fn(Vec<u8>, bool, &[PathBuf]) -> std::result::Result<String, String> + 'static,
    on_export_page: impl Fn(ExportedPageImage, &ExportTarget) -> std::result::Result<String, String>
        + Send
        + Sync
        + 'static,
    config: maktab_kit::update::UpdateConfig,
    installed: bool,
    backend: Arc<dyn update::UpdateBackend>,
) -> std::result::Result<ViewerWindow, slint::PlatformError> {
    window_locked_inner(
        bytes,
        limits,
        filename,
        rtl,
        Some(Box::new(on_save)),
        Some(Arc::new(on_export_page)),
        update::UpdaterSetup::Custom {
            config: Box::new(config),
            installed,
            active_doc_path,
            backend,
        },
    )
}

fn window_locked_inner(
    bytes: Vec<u8>,
    limits: Limits,
    filename: String,
    rtl: bool,
    save_sink: Option<SaveSink>,
    export_sink: Option<ExportPageSink>,
    updater_setup: update::UpdaterSetup,
) -> std::result::Result<ViewerWindow, slint::PlatformError> {
    let (win, binding) = new_window_inner(updater_setup)?;
    win.set_can_save(save_sink.is_some());
    win.set_rtl(rtl);
    win.set_doc_title(filename.clone().into());
    portable::describe(&win, &bytes, limits);
    win.set_password_required(true);

    let weak = win.as_weak();
    let bytes = Rc::new(RefCell::new(Some(bytes)));
    let save_sink = Rc::new(RefCell::new(save_sink));
    let export_sink = Rc::new(RefCell::new(export_sink));
    let installing_flag = Arc::clone(&binding.installing_flag);
    win.on_unlock_password(move |pw| {
        if installing_flag.load(Ordering::SeqCst) {
            return;
        }
        let Some(w) = weak.upgrade() else {
            return;
        };
        let rtl_now = w.get_rtl();
        let Some(raw) = bytes.borrow().clone() else {
            return;
        };
        match portable::unlock(&w, raw, pw.as_str(), limits, filename.clone()) {
            Ok(session) => {
                // Drop retained raw buffer once unlocked so memory isn't held twice.
                *bytes.borrow_mut() = None;
                w.set_password_error("".into());
                w.set_password_required(false);
                let s_sink = save_sink.borrow_mut().take();
                let e_sink = export_sink.borrow_mut().take();
                if let Err(err) =
                    bind_session_inner(&w, session, rtl_now, s_sink, e_sink, Rc::clone(&binding))
                {
                    w.set_error_text(format!("Viewer setup error: {err}").into());
                }
            }
            Err(Error::CertificateRequired { .. }) => {
                w.set_password_error(portable::key_error(rtl_now))
            }
            Err(Error::PasswordRequired) => {
                w.set_password_error(
                    if rtl_now {
                        "كلمة المرور غير صحيحة. حاول مرة أخرى."
                    } else {
                        "Incorrect password. Please try again."
                    }
                    .into(),
                );
            }
            Err(err) => {
                w.set_password_error(format!("{err}").into());
            }
        }
    });

    Ok(win)
}

#[cfg(not(target_arch = "wasm32"))]
fn certificate_action(
    action: i32,
    pdf: Vec<u8>,
    reason: &str,
    location: &str,
    visible: bool,
    ar: bool,
) -> Option<std::result::Result<String, String>> {
    use wathaeq_core::signature::certificate;
    let a = usize::from(ar);
    let pick = |labels: [&str; 2]| {
        rfd::FileDialog::new()
            .set_title(labels[a])
            .add_filter("PEM", &["pem", "crt", "key"])
            .pick_file()
    };
    if action != 2 {
        return Some(certificate::check(&pdf, None, ar));
    }
    let cert = pick([
        "Signer certificate chain (PEM)",
        "سلسلة شهادة الموقّع (\u{2068}PEM\u{2069})",
    ])?;
    let private = pick([
        "Unencrypted PKCS#8 PEM private key",
        "المفتاح الخاص غير المشفر (\u{2068}PKCS#8 PEM\u{2069})",
    ])?;
    let dest = rfd::FileDialog::new()
        .set_title(
            [
                "Save signed copy to a new file",
                "حفظ النسخة الموقعة في ملف جديد",
            ][a],
        )
        .add_filter("PDF", &["pdf"])
        .set_file_name("signed.pdf")
        .save_file()?;
    Some(
        certificate::sign(pdf, &cert, &private, reason, location, visible).and_then(|data| {
            wathaeq_core::write_atomic_create_new(&dest, &data).map_err(|_| {
                [
                    "Cannot save. Choose a new writable filename.",
                    "تعذر الحفظ. اختر اسمًا جديدًا في مجلد قابل للكتابة.",
                ][a]
                    .to_string()
            })?;
            Ok([
                "Signed copy saved. Open it to check the signature.",
                "حُفظت نسخة موقعة. افتحها لفحص التوقيع.",
            ][a]
                .into())
        }),
    )
}

/// Populate `win` properties and wire all background render/search/interaction callbacks for `session`.
fn bind_session_inner(
    win: &ViewerWindow,
    session: Session,
    rtl: bool,
    save_sink: Option<SaveSink>,
    export_sink: Option<ExportPageSink>,
    updater_binding: Rc<update::WindowUpdaterBinding>,
) -> std::result::Result<(), slint::PlatformError> {
    let state = Rc::new(RefCell::new(session));
    bind_session(win, state, rtl, save_sink, export_sink, updater_binding)
}

/// [`bind_session_inner`] for a session that outlives this binding, such as a tab's.
fn bind_session(
    win: &ViewerWindow,
    state: Rc<RefCell<Session>>,
    rtl: bool,
    save_sink: Option<SaveSink>,
    export_sink: Option<ExportPageSink>,
    updater_binding: Rc<update::WindowUpdaterBinding>,
) -> std::result::Result<(), slint::PlatformError> {
    win.set_mark_kind(0);
    win.set_mark_ready(false);
    win.set_mark_preview(Image::default());
    let session = state.borrow();
    let installing_flag = Arc::clone(&updater_binding.installing_flag);
    let active_exports = Arc::clone(&updater_binding.active_exports);
    win.set_rtl(rtl);

    let page_count = session.document().page_count();

    win.set_doc_title(session.title().into());
    win.set_pages(page_count as i32);
    layout::show_sizes(win, &session);

    let versions = Rc::new(VecModel::from(vec![0i32; page_count * 2]));
    let marks = Rc::new(VecModel::from(vec![0i32; page_count]));
    win.set_versions(versions.clone().into());
    win.set_marks(marks.clone().into());

    win.set_outline(Rc::new(VecModel::from(session.visible_outline())).into());

    session.show_layers(win);
    win.set_attachments(attached::entries(session.document()));
    win.global::<Attached>()
        .set_more(session.document().has_more_embedded_files());

    #[cfg(not(target_arch = "wasm32"))]
    {
        win.set_certificate_enabled(true);
        win.set_certificate_report("".into());
        let weak = win.as_weak();
        let source = Rc::clone(&state);
        win.on_certificate_action(move |action, reason, location, visible| {
            let Some(w) = weak.upgrade() else { return };
            let ar = w.get_rtl();
            let a = usize::from(ar);
            let pdf = {
                let s = source.borrow();
                if s.edit.is_dirty() || s.edit.revision() != 0 || s.edit.requires_decrypt_consent()
                {
                    let message = [
                        "Open a saved, unencrypted PDF before checking or signing.",
                        "افتح ملفًا محفوظًا وغير مشفر قبل الفحص أو التوقيع.",
                    ][a];
                    w.set_certificate_report(message.into());
                    w.set_status(message.into());
                    return;
                }
                s.document().raw_pdf().data().as_ref().to_vec()
            };
            let result =
                certificate_action(action, pdf, reason.as_str(), location.as_str(), visible, ar);
            if let Some(result) = result {
                let message = result.unwrap_or_else(|e| e);
                w.set_status(message.lines().next().unwrap_or_default().into());
                w.set_certificate_report(message.into());
            }
        });
    }

    show_security(win, &session);
    #[cfg(not(target_arch = "wasm32"))]
    signatures::bind(win, &state);
    win.set_truncation_notice(session.truncation_notice(rtl).into());
    win.set_footer_meta(session.footer_meta(rtl).into());
    let encrypted = session.edit_session().requires_decrypt_consent();
    win.set_doc_encrypted(encrypted);
    if encrypted {
        win.set_save_compact(true);
    }
    sync_organizer_ui(win, &session);

    // Background render worker sharing ONE `Mutex<RenderQueueState>` so epoch checks, document
    // snapshots, and queue pops are strictly atomic (zero race admitting stale pixels across edits).
    let queue = Arc::new(Mutex::new(RenderQueueState::new(Arc::clone(
        session.screen(),
    ))));
    let worker_queue = Arc::clone(&queue);
    let (wake_tx, wake_rx) = mpsc::channel::<()>();
    let (done_tx, done_rx) = mpsc::channel::<RenderOutcome>();
    let weak_for_worker = win.as_weak();

    if let Err(err) = std::thread::Builder::new()
        .name("wathaeq-render".to_string())
        .spawn(move || 'worker: loop {
            let (cached_epoch, doc_arc) = {
                let Ok(guard) = worker_queue.lock() else {
                    return;
                };
                (guard.epoch, Arc::clone(&guard.doc))
            };
            let render_cache = RenderCache::new();
            loop {
                loop {
                    let next = {
                        let Ok(mut guard) = worker_queue.lock() else {
                            return;
                        };
                        guard.start_for_epoch(cached_epoch)
                    };
                    let Some((epoch, gen, job, stop)) = next else {
                        let epoch_changed = worker_queue
                            .lock()
                            .map(|g| g.epoch != cached_epoch)
                            .unwrap_or(false);
                        if epoch_changed {
                            continue 'worker;
                        }
                        break;
                    };
                    let opts = RenderOptions {
                        rotation: job.rotation,
                        invert_paper: job.invert_paper,
                        ..Default::default()
                    };
                    let res = paper::render(&doc_arc, job, opts, &stop, &render_cache);
                    let outcome = match res {
                        Ok((pixels, partial)) => RenderOutcome::Ready {
                            epoch,
                            gen,
                            key: job,
                            pixels,
                            partial,
                        },
                        Err(Error::Cancelled) => RenderOutcome::Cancelled {
                            epoch,
                            gen,
                            key: job,
                        },
                        Err(err) => {
                            tracing::warn!(page = job.page, %err, "page render failed");
                            RenderOutcome::Failed { epoch, gen }
                        }
                    };
                    if let Ok(mut guard) = worker_queue.lock() {
                        guard.finish_for_epoch(epoch, gen, job);
                    }
                    let _ = done_tx.send(outcome);
                    let weak_clone = weak_for_worker.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = weak_clone.upgrade() {
                            w.invoke_drain();
                        }
                    });
                }
                if wake_rx.recv().is_err() {
                    break 'worker;
                }
            }
        })
    {
        tracing::error!(%err, "failed to spawn background render worker");
        win.set_error_text(
            if rtl {
                "تعذّر بدء مهمة العرض في الخلفية."
            } else {
                "Could not start background rendering."
            }
            .into(),
        );
    }

    drop(session);
    {
        let state = Rc::clone(&state);
        let queue = Arc::clone(&queue);
        let versions = Rc::clone(&versions);
        let weak = win.as_weak();
        win.global::<Layers>().on_toggle(move |index| {
            let Some(win) = weak.upgrade() else {
                return false;
            };
            let Ok(i) = usize::try_from(index) else {
                return false;
            };
            let items = win.global::<Layers>().get_items();
            let Some(mut layer) = items.row_data(i) else {
                return false;
            };
            if layer.locked {
                return layer.shown;
            }
            let mut s = state.borrow_mut();
            let previous = s
                .layer_choices
                .insert(i, (layer.name.to_string(), !layer.shown));
            if s.update_layers().is_err() {
                s.layer_choices.remove(&i);
                if let Some(old) = previous {
                    s.layer_choices.insert(i, old);
                }
                win.set_error_text(
                    if win.get_rtl() {
                        "تعذّر تغيير عرض الطبقة."
                    } else {
                        "Could not change layer visibility."
                    }
                    .into(),
                );
                return layer.shown;
            }
            layer.shown = !layer.shown;
            s.page_cache.clear();
            s.thumb_cache.clear();
            s.markup.stale.clear();
            s.partial_pages.clear();
            let epoch = queue
                .lock()
                .map(|mut q| q.advance_doc(Arc::clone(s.screen())))
                .unwrap_or_default();
            let pages = s.doc.page_count();
            drop(s);
            items.set_row_data(i, layer.clone());
            versions.set_vec(vec![(epoch as i32).wrapping_mul(1024); pages * 2]);
            win.set_partial_notice(false);
            win.set_error_text("".into());
            tracing::debug!(visible = layer.shown, "changed layer visibility");
            layer.shown
        });
    }
    state.borrow_mut().paper = win.get_paper_mode();
    print::bind(win, Rc::clone(&state));
    // One switch for the window, whatever file shows in it.
    state.borrow_mut().set_invert_paper(win.get_invert_paper());
    let done_rx = Rc::new(RefCell::new(done_rx));

    let results = Rc::new(VecModel::<SearchRow>::default());
    win.set_search_rows(results.clone().into());
    win.set_selected_result(-1);
    // Background search coordination (cancels superseded queries cleanly).
    let search_gen = Rc::new(RefCell::new(0u64));
    let search_cancel: Rc<RefCell<Option<Arc<AtomicBool>>>> = Rc::new(RefCell::new(None));
    let (search_done_tx, search_done_rx) = mpsc::channel::<SearchOutcome>();

    // Background streaming image export coordination with generation tracking and serialized
    // sink delivery so superseded/cancelled workers never overwrite newer status or output files.
    let export_gen = Rc::new(RefCell::new(0u64));
    let export_cancel: Rc<RefCell<Option<Arc<AtomicBool>>>> = Rc::new(RefCell::new(None));
    let export_write_lock: Arc<Mutex<()>> = Arc::new(Mutex::new(()));
    let (export_done_tx, export_done_rx) = mpsc::channel::<ExportOutcome>();
    let export_done_rx = Rc::new(RefCell::new(export_done_rx));
    {
        let export_gen = Rc::clone(&export_gen);
        let export_done_rx = Rc::clone(&export_done_rx);
        let weak = win.as_weak();
        let drain = move || {
            let active_gen = *export_gen.borrow();
            while let Ok(outcome) = export_done_rx.borrow().try_recv() {
                if outcome.gen != active_gen {
                    continue;
                }
                if let Some(w) = weak.upgrade() {
                    let rtl_now = w.get_rtl();
                    match outcome.result {
                        Ok((summary, saved_paths)) => {
                            let base = crate::plural::format_exported_pages(
                                summary.exported_pages,
                                rtl_now,
                            );
                            let mut msg = match saved_paths.as_slice() {
                                [] => base,
                                [single] => format!("{base}: {single}"),
                                [first, rest @ ..] => {
                                    if rtl_now {
                                        format!("{base}: {first} (+{} أخرى)", rest.len())
                                    } else {
                                        format!("{base}: {first} (+{} more)", rest.len())
                                    }
                                }
                            };
                            if !summary.partial_pages.is_empty()
                                || !summary.clamped_pages.is_empty()
                            {
                                msg.push_str(if rtl_now {
                                    " (تحذير: بعض الصفحات غير مكتملة أو مقيدة الدقة)"
                                } else {
                                    " (warning: some pages were partial or resolution-clamped)"
                                });
                            }
                            w.set_error_text("".into());
                            w.set_status(msg.into());
                        }
                        Err(err) => {
                            w.set_error_text(err.into());
                        }
                    }
                }
            }
        };
        // Exports of files that were showing before keep running and still report here.
        let drains = Rc::clone(&updater_binding.export_drains);
        for earlier in drains.borrow().iter() {
            earlier();
        }
        if !active_exports.busy() {
            drains.borrow_mut().clear();
        }
        drains.borrow_mut().push(Rc::new(drain));
        win.on_drain_export(move || {
            let all = drains.borrow().clone();
            for drain in all {
                drain();
            }
        });
    }

    // Drain completed renders ONLY in `on_drain` (keeps pure `raster`/`partial` callbacks side-effect-free).
    {
        let state = Rc::clone(&state);
        let queue = Arc::clone(&queue);
        let done_rx = Rc::clone(&done_rx);
        let versions = Rc::clone(&versions);
        let weak = win.as_weak();
        win.on_drain(move || {
            let mut updated = false;
            let mut render_failed = false;
            while let Ok(outcome) = done_rx.borrow().try_recv() {
                match outcome {
                    RenderOutcome::Ready {
                        epoch,
                        gen,
                        key,
                        pixels,
                        partial,
                    } => {
                        let valid_slot = queue
                            .lock()
                            .map(|q| q.accepts_outcome(epoch, gen, Some(key)))
                            .unwrap_or(false);
                        if !valid_slot {
                            continue;
                        }
                        let mut s = state.borrow_mut();
                        if key.rotation != s.options.rotation
                            || key.invert_paper != s.options.invert_paper
                            || key.paper != s.paper
                        {
                            continue;
                        }
                        s.markup.stale.remove(&(key.page, key.thumbnail));
                        let pinned = s.visible_pages.clone();
                        let inserted = if key.thumbnail {
                            s.thumb_cache.insert(key, pixels, partial, &pinned)
                        } else {
                            s.page_cache.insert(key, pixels, partial, &pinned)
                        };
                        if !inserted {
                            // Never bump versions if insertion failed; avoids infinite render loops.
                            tracing::warn!(
                                page = key.page,
                                thumb = key.thumbnail,
                                "rendered bitmap exceeded cache budget"
                            );
                            continue;
                        }
                        if !key.thumbnail || partial {
                            let existing = s.partial_pages.get(&key.page).copied().unwrap_or(false);
                            s.partial_pages.insert(
                                key.page,
                                if key.thumbnail {
                                    existing || partial
                                } else {
                                    partial
                                },
                            );
                        }
                        let slot = key.page * 2 + usize::from(key.thumbnail);
                        if let Some(v) = versions.row_data(slot) {
                            versions.set_row_data(slot, v.wrapping_add(1));
                        }
                        if !key.thumbnail {
                            let thumb_slot = key.page * 2 + 1;
                            if let Some(tv) = versions.row_data(thumb_slot) {
                                versions.set_row_data(thumb_slot, tv.wrapping_add(1));
                            }
                        }
                        updated = true;
                    }
                    RenderOutcome::Cancelled { epoch, gen, key } => {
                        // If a previously cancelled page is currently visible & still desired,
                        // bump its version so Slint re-queries `raster` cleanly.
                        let still_desired = queue
                            .lock()
                            .map(|q| q.accepts_outcome(epoch, gen, Some(key)))
                            .unwrap_or(false);
                        if still_desired {
                            let is_visible = state.borrow().visible_pages.contains(&key.page);
                            if is_visible && !key.thumbnail {
                                let slot = key.page * 2;
                                if let Some(v) = versions.row_data(slot) {
                                    versions.set_row_data(slot, v.wrapping_add(1));
                                }
                            }
                        }
                    }
                    RenderOutcome::Failed { epoch, gen } => {
                        let matches_live = queue
                            .lock()
                            .map(|q| q.accepts_outcome(epoch, gen, None))
                            .unwrap_or(false);
                        if matches_live {
                            render_failed = true;
                        }
                    }
                }
            }
            if let Some(w) = weak.upgrade() {
                if updated {
                    w.set_partial_notice(state.borrow().any_visible_partial());
                    // A page that drew takes back only what a page said, never why a save failed.
                    if RENDER_FAILED.contains(&w.get_error_text().as_str()) {
                        w.set_error_text("".into());
                    }
                } else if render_failed {
                    w.set_error_text(RENDER_FAILED[usize::from(w.get_rtl())].into());
                }
            }
        });
    }

    // A folder hit identifies the original UTF-8 range, even among repeated words.
    let requested = Rc::new(std::cell::Cell::new(None::<SearchMatch>));
    {
        let requested = Rc::clone(&requested);
        win.global::<FolderSearch>()
            .on_reveal(move |page, start, end| {
                requested.set(Some(SearchMatch {
                    page: page as usize,
                    start: start as usize,
                    end: end as usize,
                }));
            });
    }
    // Append in document order. A user choice during scanning survives completion.
    {
        let state = Rc::clone(&state);
        let search_gen = Rc::clone(&search_gen);
        let results = Rc::clone(&results);
        let marks = Rc::clone(&marks);
        let weak = win.as_weak();
        let requested = Rc::clone(&requested);
        win.on_drain_search(move || {
            let Some(w) = weak.upgrade() else { return };
            let rtl = w.get_rtl();
            while let Ok(outcome) = search_done_rx.try_recv() {
                if outcome.gen != *search_gen.borrow() {
                    continue;
                }
                for (hit, context) in outcome.matches.iter().zip(outcome.snippets) {
                    results.push(SearchRow {
                        page: hit.page as i32 + 1,
                        context: context.into(),
                    });
                }
                let page = outcome.matches.first().map(|m| m.page);
                let mut s = state.borrow_mut();
                let target = requested.get().and_then(|wanted| {
                    outcome
                        .matches
                        .iter()
                        .position(|hit| *hit == wanted)
                        .map(|i| i + s.matches.len())
                });
                s.matches.extend(outcome.matches);
                let done = outcome.finished.is_some();
                s.matches_capped = outcome.finished == Some(Ok(true));
                let missing = done && requested.get().is_some() && target.is_none();
                let jump = if let Some(index) = target {
                    requested.set(None);
                    Some(s.select_match(index, rtl))
                } else if requested.get().is_some() {
                    if done {
                        requested.set(None);
                    }
                    None
                } else if s.active_match.is_none()
                    && !s.matches.is_empty()
                    && (done || !outcome.backward)
                {
                    Some(s.step_match(outcome.backward, rtl))
                } else {
                    None
                };
                let status = if missing {
                    if rtl {
                        "تغيّر الملف أو لم تعد النتيجة موجودة"
                    } else {
                        "File changed or match no longer available"
                    }
                    .to_string()
                } else if outcome.finished == Some(Err(())) {
                    s.last_query.clear();
                    if rtl {
                        "تعذّر إكمال البحث"
                    } else {
                        "Search incomplete"
                    }
                    .to_string()
                } else if done {
                    s.format_search_status(rtl)
                } else {
                    format!("{} · {}", SEARCHING[usize::from(rtl)], s.matches.len())
                };
                let selected = s.active_match.map_or(-1, |i| i as i32);
                drop(s);
                w.set_search_busy(!done);
                w.set_selected_result(selected);
                w.set_status(status.into());
                if let Some(i) = page {
                    if let Some(v) = marks.row_data(i) {
                        marks.set_row_data(i, v.wrapping_add(1));
                    }
                }
                if let Some((idx, y, _)) = jump {
                    w.set_match_y(y);
                    w.invoke_travel(idx, y, true);
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let weak = win.as_weak();
        let marks = Rc::clone(&marks);
        win.on_choose_result(move |index| {
            let Some(w) = weak.upgrade() else { return };
            let mut s = state.borrow_mut();
            if index as usize >= s.matches.len() {
                return;
            }
            let (page, y, status) = s.select_match(index as usize, w.get_rtl());
            drop(s);
            w.set_selected_result(index);
            w.set_match_y(y);
            w.set_status(status.into());
            for i in 0..marks.row_count() {
                if let Some(v) = marks.row_data(i) {
                    marks.set_row_data(i, v.wrapping_add(1));
                }
            }
            w.invoke_travel(page, y, true);
        });
    }

    // Wire `raster` callback (no Slint model mutations inside pure callback)
    {
        let state = Rc::clone(&state);
        let queue = Arc::clone(&queue);
        let wake_tx = wake_tx.clone();
        win.on_raster(move |page, scale, thumb, _ver| {
            let page = page.max(0) as usize;
            let mut s = state.borrow_mut();
            let bounded_scale = s.fit_scale_to_cache(page, scale, thumb);
            let mut key = RenderKey::new(page, bounded_scale, thumb, s.options);
            key.paper = s.paper;
            let cached = if thumb {
                s.thumb_cache.get(key)
            } else {
                s.page_cache.get(key)
            };
            if let Some((pixels, partial)) = cached {
                // Keep desired-key state synchronized and retire any superseded in-flight render
                // for this slot (e.g., zoom A -> B -> A where A is still cached) so B cannot
                // later overwrite A's partial status or waste worker/cache resources.
                if let Ok(mut q) = queue.lock() {
                    q.reqs.mark_satisfied(key);
                }
                if !thumb {
                    s.partial_pages.insert(page, partial);
                }
                return Image::from_rgba8(pixels);
            }
            if let Ok(mut q) = queue.lock() {
                if q.reqs.request(key) {
                    let _ = wake_tx.send(());
                }
            }
            // Until the new picture is ready, keep the page as it was before its marks changed.
            s.markup
                .stale
                .get(&(page, thumb))
                .map(|p| Image::from_rgba8(p.clone()))
                .unwrap_or_default()
        });
    }

    // Wire `partial` callback (authoritative page degradation status across banner & thumbnails)
    {
        let state = Rc::clone(&state);
        win.on_partial(move |page, _scale, _thumb, _ver| {
            let page = page.max(0) as usize;
            state
                .borrow()
                .partial_pages
                .get(&page)
                .copied()
                .unwrap_or(false)
        });
    }

    // Wire `scrolled` callback (handles BOTH continuous-scroll and single-page mode accurately!)
    {
        let state = Rc::clone(&state);
        let queue = Arc::clone(&queue);
        let weak = win.as_weak();
        win.on_scrolled(move |view_top, view_h, scale, gap| {
            let mut s = state.borrow_mut();
            let total = s.doc.page_count();
            if total == 0 {
                return;
            }
            let (single_mode, cur_page_1based) = weak
                .upgrade()
                .map(|w| (w.get_single_page_mode(), w.get_current_page()))
                .unwrap_or((false, 1));

            let visible = if weak.upgrade().is_some_and(|w| w.get_presenting()) {
                vec![(cur_page_1based.max(1) as usize - 1).min(total - 1)]
            } else if single_mode {
                let idx = (cur_page_1based.max(1) as usize - 1).min(total - 1);
                s.row_mates(idx)
            } else {
                let metrics = s.page_metrics();
                let (vis, dominant) =
                    visible_in_rows(&metrics, s.rows, view_top, view_h, scale, gap);
                // A page keeps being the current one while its row is, first in it or not.
                let current = cur_page_1based.max(1) as usize - 1;
                let row = |page| s.rows.of(page);
                let moved = |best: &usize| current >= total || row(*best) != row(current);
                if let Some(best_page) = dominant.filter(moved) {
                    if let Some(w) = weak.upgrade() {
                        w.set_current_page((best_page + 1) as i32);
                    }
                }
                vis
            };

            if !visible.is_empty() {
                if let Ok(mut q) = queue.lock() {
                    q.reqs.prune_offscreen(&visible);
                }
                let moved = s.visible_pages != visible;
                s.visible_pages = visible;
                if let Some(w) = weak.upgrade().filter(|_| moved) {
                    read::moved(&w);
                }
            }
            if let Some(w) = weak.upgrade() {
                w.set_partial_notice(s.any_visible_partial());
            }
        });
    }

    // Wire `highlights` (returns immediately with zero extraction when unused)
    {
        let state = Rc::clone(&state);
        #[cfg(not(target_arch = "wasm32"))]
        let (queue, weak) = (Rc::new(selection::Viewport::default()), win.as_weak());
        win.on_highlights(move |page, _mark| {
            #[cfg(not(target_arch = "wasm32"))]
            {
                let page = page.max(0) as usize;
                let s = state.borrow();
                if s.selection
                    .is_some_and(|span| span.to.1 == usize::MAX && span.pages().contains(&page))
                    && s.recent.borrow_mut().lookup(page).is_none()
                {
                    queue.request(&weak, &state, page);
                    return Default::default();
                }
            }
            let boxes = state.borrow().highlights_for_page(page.max(0) as usize);
            Rc::new(VecModel::from(boxes)).into()
        });
    }

    picture::bind(win, &state, export_sink.clone(), &active_exports);
    selection::bind(win, &state, &updater_binding.copying);

    // What an update brings back of the selection.
    {
        let state = Rc::clone(&state);
        win.on_selected_range(move || match state.borrow().selection {
            // More than one page is not brought back.
            Some(selection::Span {
                from: (page, from),
                to: (last, to),
            }) if page == last => format!("{page} {from} {to}").into(),
            _ => "".into(),
        });
    }
    {
        let state = Rc::clone(&state);
        let marks = Rc::clone(&marks);
        win.on_select_range_again(move |page, from, to| {
            let (Ok(page), Ok(from), Ok(to)) = (
                usize::try_from(page),
                usize::try_from(from),
                usize::try_from(to),
            ) else {
                return;
            };
            let mut s = state.borrow_mut();
            // The file may have changed since.
            let fits = page < s.doc.page_count()
                && from < to
                && s.doc
                    .page_text(page)
                    .is_ok_and(|text| text.text.get(from..to).is_some());
            if fits {
                s.selection = Some(selection::Span {
                    from: (page, from),
                    to: (page, to),
                });
                s.selection_anchor = Some((page, from));
                drop(s);
                if let Some(v) = marks.row_data(page) {
                    marks.set_row_data(page, v.wrapping_add(1));
                }
            }
        });
    }

    // Stepping through a partial list must keep its worker alive.
    {
        let state = Rc::clone(&state);
        let marks = Rc::clone(&marks);
        let search_gen = Rc::clone(&search_gen);
        let search_cancel = Rc::clone(&search_cancel);
        let results = Rc::clone(&results);
        let weak = win.as_weak();
        let last_options = std::cell::Cell::new(SearchOptions::default());
        win.on_find(move |query, back| {
            requested.set(None);
            let Some(w) = weak.upgrade() else { return -1 };
            let options = SearchOptions {
                exact: w.get_exact_letters(),
                whole_words: w.get_whole_words(),
            };
            let q = query.to_string();
            if state.borrow().last_query == q
                && !q.trim().is_empty()
                && options == last_options.get()
            {
                let s = state.borrow();
                let len = s.matches.len();
                if len > 0 {
                    let index = match (s.active_match, back) {
                        (Some(i), false) => (i + 1) % len,
                        (Some(i), true) => (i + len - 1) % len,
                        (None, true) => len - 1,
                        (None, false) => 0,
                    };
                    drop(s);
                    w.invoke_choose_result(index as i32);
                }
                return -1;
            }
            last_options.set(options);
            if let Some(prev) = search_cancel.borrow_mut().take() {
                prev.store(true, Ordering::Relaxed);
            }
            let gen = search_gen.borrow().wrapping_add(1);
            *search_gen.borrow_mut() = gen;
            let doc = {
                let mut s = state.borrow_mut();
                s.last_query.clone_from(&q);
                s.matches.clear();
                s.active_match = None;
                s.matches_capped = false;
                Arc::clone(&s.doc)
            };
            results.set_vec(Vec::new());
            w.set_selected_result(-1);
            for i in 0..marks.row_count() {
                if let Some(v) = marks.row_data(i) {
                    marks.set_row_data(i, v.wrapping_add(1));
                }
            }
            w.set_search_busy(!q.trim().is_empty());
            if q.trim().is_empty() {
                w.set_status("".into());
                return -1;
            }
            w.set_status(SEARCHING[usize::from(w.get_rtl())].into());
            let cancel = Arc::new(AtomicBool::new(false));
            *search_cancel.borrow_mut() = Some(Arc::clone(&cancel));
            let tx = search_done_tx.clone();
            let weak_cb = weak.clone();
            if std::thread::Builder::new()
                .name("wathaeq-search".to_string())
                .spawn(move || {
                    let send = |matches, snippets, finished| {
                        if tx
                            .send(SearchOutcome {
                                gen,
                                matches,
                                snippets,
                                finished,
                                backward: back,
                            })
                            .is_ok()
                        {
                            let weak = weak_cb.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(w) = weak.upgrade() {
                                    w.invoke_drain_search();
                                }
                            });
                        }
                    };
                    let order: Vec<_> = (0..doc.page_count()).collect();
                    let result =
                        doc.search_progressive(&q, &order, &cancel, options, |text, hits| {
                            let snippets = hits.iter().map(|hit| snippet(text, *hit)).collect();
                            send(hits, snippets, None);
                        });
                    if !cancel.load(Ordering::Relaxed) {
                        send(Vec::new(), Vec::new(), Some(result.map_err(|_| ())));
                    }
                })
                .is_err()
            {
                state.borrow_mut().last_query.clear();
                w.set_search_busy(false);
                w.set_status(
                    if w.get_rtl() {
                        "تعذّر بدء البحث"
                    } else {
                        "Could not start search"
                    }
                    .into(),
                );
            }
            -1
        });
    }

    // Wire `activate` (links -> internal jump or safe confirmation bar / host callback)
    {
        let state = Rc::clone(&state);
        let weak = win.as_weak();
        win.on_activate(move |page, x, y| {
            let Some(target) = state.borrow().activate(page.max(0) as usize, x, y) else {
                return;
            };
            if let Some(w) = weak.upgrade() {
                match target {
                    ActivatedTarget::JumpPage(dest) => {
                        w.invoke_travel(dest as i32, 0.0, false);
                    }
                    ActivatedTarget::ExternalUri(uri) => ask_to_open(&w, &uri),
                }
            }
        });
    }
    // Wire `toggle-outline` (collapsible bookmarks)
    {
        let state = Rc::clone(&state);
        let weak = win.as_weak();
        win.on_toggle_outline(move |idx| {
            let entries = state.borrow_mut().toggle_outline_node(idx.max(0) as usize);
            if let Some(w) = weak.upgrade() {
                // Tools never work on a title that does not show.
                let titles = w.global::<Bookmarks>();
                let chosen = titles.get_chosen();
                if chosen >= 0 && !entries.iter().any(|e| e.index == chosen) {
                    titles.set_chosen(idx);
                }
                w.set_outline(Rc::new(VecModel::from(entries)).into());
            }
        });
    }

    // Wire `rtl-changed` (recompute all Rust-formatted localized strings on runtime switch)
    {
        let state = Rc::clone(&state);
        let weak = win.as_weak();
        win.on_rtl_changed(move |rtl_now| {
            let s = state.borrow();
            let trunc = s.truncation_notice(rtl_now);
            let footer = s.footer_meta(rtl_now);
            let status = s.format_search_status(rtl_now);
            if let Some(w) = weak.upgrade() {
                show_security(&w, &s);
                #[cfg(not(target_arch = "wasm32"))]
                signatures::sync(&w, &s);
                w.set_truncation_notice(trunc.into());
                w.set_footer_meta(footer.into());
                w.set_status(status.into());
            }
        });
    }

    // Wire `rotate-changed` and `invert-changed` (bumps generation, resets partial flags)
    {
        let state = Rc::clone(&state);
        let queue = Arc::clone(&queue);
        let versions = Rc::clone(&versions);
        let marks = Rc::clone(&marks);
        let weak = win.as_weak();
        win.on_rotate_changed(move |rot| {
            // Typed words go onto the page as it was turned until now.
            let from = i32::from(state.borrow().options.rotation);
            if let Some(w) = weak.upgrade() {
                w.global::<Writing>().invoke_finish(false);
            }
            if let Ok(mut q) = queue.lock() {
                q.reqs.clear_all();
            }
            let mut s = state.borrow_mut();
            s.set_rotation(rot.max(0) as u16);
            if let Some(w) = weak.upgrade() {
                layout::show_sizes(&w, &s);
                read::refresh(&w);
                w.set_partial_notice(false);
                forms::sync(&w, &mut s);
                sign::sync(&w, &s);
                #[cfg(not(target_arch = "wasm32"))]
                signatures::sync(&w, &s);
                drop(s);
                w.global::<Writing>().invoke_turned(from);
            }
            for i in 0..versions.row_count() {
                if let Some(v) = versions.row_data(i) {
                    versions.set_row_data(i, v.wrapping_add(1));
                }
            }
            for i in 0..marks.row_count() {
                if let Some(v) = marks.row_data(i) {
                    marks.set_row_data(i, v.wrapping_add(1));
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let queue = Arc::clone(&queue);
        let versions = Rc::clone(&versions);
        let weak = win.as_weak();
        win.on_invert_changed(move |invert| {
            if let Ok(mut q) = queue.lock() {
                q.reqs.clear_all();
            }
            let mut session = state.borrow_mut();
            session.set_invert_paper(invert);
            if let Some(w) = weak.upgrade() {
                session.set_reading_paper(w.get_paper_mode());
            }
            session.partial_pages.clear();
            drop(session);
            if let Some(w) = weak.upgrade() {
                w.set_partial_notice(false);
            }
            for i in 0..versions.row_count() {
                if let Some(v) = versions.row_data(i) {
                    versions.set_row_data(i, v.wrapping_add(1));
                }
            }
        });
    }

    // Shared helper synchronizing the live reader & thumbnail models after any organizer edit.
    let refresh_reader: RefreshReader = {
        let queue = Arc::clone(&queue);
        let versions = Rc::clone(&versions);
        let marks = Rc::clone(&marks);
        let search_gen = Rc::clone(&search_gen);
        let search_cancel = Rc::clone(&search_cancel);
        Rc::new(move |w: &ViewerWindow, s: &mut Session| {
            match s.sync_live_document() {
                Ok(true) => {
                    w.set_mark_ready(false);
                    // The page under a held button may be another one now.
                    if w.invoke_drag_cancel() {
                        s.selection = None;
                        s.selection_anchor = None;
                    }
                    if let Some(prev) = search_cancel.borrow_mut().take() {
                        prev.store(true, Ordering::Relaxed);
                        // The search that stops here has nothing more to say.
                        if w.get_search_busy() {
                            w.set_search_busy(false);
                            s.last_query.clear();
                            s.matches.clear();
                            s.active_match = None;
                            w.set_status("".into());
                        }
                    }
                    {
                        let mut g = search_gen.borrow_mut();
                        *g = g.wrapping_add(1);
                    }
                    if s.last_query.is_empty() {
                        results.set_vec(Vec::new());
                        w.set_selected_result(-1);
                    }
                    // Atomically bump epoch, replace Document snapshot, and clear/cancel render queue!
                    let ver_base = if let Ok(mut q) = queue.lock() {
                        let ep = q.advance_doc(Arc::clone(s.screen()));
                        (ep as i32).wrapping_mul(1024)
                    } else {
                        1
                    };
                    let new_count = s.document().page_count();
                    let rtl_now = w.get_rtl();
                    versions.set_vec(vec![ver_base; new_count * 2]);
                    marks.set_vec(vec![ver_base; new_count]);
                    w.set_pages(new_count as i32);
                    layout::show_sizes(w, s);
                    read::refresh(w);
                    w.set_outline(Rc::new(VecModel::from(s.visible_outline())).into());
                    s.show_layers(w);
                    w.set_attachments(attached::entries(s.document()));
                    w.global::<Attached>()
                        .set_more(s.document().has_more_embedded_files());
                    links::close(w);
                    bookmarks::forget(w, s.document().outline().len());
                    w.set_footer_meta(s.footer_meta(rtl_now).into());
                    w.set_partial_notice(false);
                    let max_page = (new_count.max(1)) as i32;
                    if w.get_current_page() > max_page {
                        w.set_current_page(max_page);
                    } else if w.get_current_page() < 1 {
                        w.set_current_page(1);
                    }
                }
                Ok(false) => {}
                Err(err) => {
                    w.set_error_text(format!("{err}").into());
                }
            }
            sync_organizer_ui(w, s);
            places::changed(w);
            markup::sync(w, s);
            forms::sync(w, s);
        })
    };

    // Wire Phase 2 Page Organizer, Overlays, Undo/Redo, Save & Export callbacks
    // (all mutations strictly frozen while an in-app update handoff is active).
    {
        let state = Rc::clone(&state);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_toggle_page_select(move |idx, additive, range_shift| {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            let mut s = state.borrow_mut();
            s.toggle_organizer_page(idx.max(0) as usize, additive, range_shift);
            if let Some(w) = weak.upgrade() {
                sync_organizer_ui(&w, &s);
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_select_range(move |spec| {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            let mut s = state.borrow_mut();
            let res = s.select_organizer_range(spec.as_str());
            if let Some(w) = weak.upgrade() {
                sync_organizer_ui(&w, &s);
                match res {
                    Ok(n) => {
                        w.invoke_mark_range_inline_applied(spec);
                        w.set_error_text("".into());
                        let rtl_now = w.get_rtl();
                        w.set_status(crate::plural::format_selected_pages(n, rtl_now).into());
                    }
                    Err(err) => w.set_error_text(format!("{err}").into()),
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh_reader);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_organize_rotate(move |deg| {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            if weak.upgrade().is_some_and(|w| !writing::make_way(&w)) {
                return;
            }
            let mut s = state.borrow_mut();
            let res = s.organize_rotate(deg);
            if let Some(w) = weak.upgrade() {
                if let Err(err) = res {
                    sync_organizer_ui(&w, &s);
                    w.set_error_text(format!("{err}").into());
                } else {
                    w.set_error_text("".into());
                    refresh(&w, &mut s);
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh_reader);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_organize_rotate_page(move |idx, deg| {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            if weak.upgrade().is_some_and(|w| !writing::make_way(&w)) {
                return;
            }
            let mut s = state.borrow_mut();
            let res = s.edit.rotate_pages(&[idx.max(0) as usize], deg);
            if let Some(w) = weak.upgrade() {
                if let Err(err) = res {
                    sync_organizer_ui(&w, &s);
                    w.set_error_text(format!("{err}").into());
                } else {
                    w.set_error_text("".into());
                    refresh(&w, &mut s);
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh_reader);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_organize_move(move |delta| {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            if weak.upgrade().is_some_and(|w| !writing::make_way(&w)) {
                return;
            }
            let mut s = state.borrow_mut();
            let res = s.organize_move(delta);
            if let Some(w) = weak.upgrade() {
                if let Err(err) = res {
                    sync_organizer_ui(&w, &s);
                    w.set_error_text(format!("{err}").into());
                } else {
                    w.set_error_text("".into());
                    refresh(&w, &mut s);
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh_reader);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_organize_drag_move(move |from, to| {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            if weak.upgrade().is_some_and(|w| !writing::make_way(&w)) {
                return;
            }
            let mut s = state.borrow_mut();
            let res = s.organize_drag_move(from.max(0) as usize, to.max(0) as usize);
            if let Some(w) = weak.upgrade() {
                if let Err(err) = res {
                    sync_organizer_ui(&w, &s);
                    w.set_error_text(format!("{err}").into());
                } else {
                    w.set_error_text("".into());
                    refresh(&w, &mut s);
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh_reader);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_organize_delete(move || {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            if weak.upgrade().is_some_and(|w| !writing::make_way(&w)) {
                return;
            }
            let mut s = state.borrow_mut();
            let res = s.organize_delete();
            if let Some(w) = weak.upgrade() {
                if let Err(err) = res {
                    sync_organizer_ui(&w, &s);
                    w.set_error_text(format!("{err}").into());
                } else {
                    w.set_error_text("".into());
                    refresh(&w, &mut s);
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh_reader);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_organize_delete_page(move |idx| {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            if weak.upgrade().is_some_and(|w| !writing::make_way(&w)) {
                return;
            }
            let mut s = state.borrow_mut();
            let p = idx.max(0) as usize;
            let res = s.organize_delete_single(p);
            if let Some(w) = weak.upgrade() {
                if let Err(err) = res {
                    sync_organizer_ui(&w, &s);
                    w.set_error_text(format!("{err}").into());
                } else {
                    w.set_error_text("".into());
                    refresh(&w, &mut s);
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh_reader);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_organize_insert_blank(move || {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            if weak.upgrade().is_some_and(|w| !writing::make_way(&w)) {
                return;
            }
            let mut s = state.borrow_mut();
            let res = s.organize_insert_blank();
            if let Some(w) = weak.upgrade() {
                if let Err(err) = res {
                    sync_organizer_ui(&w, &s);
                    w.set_error_text(format!("{err}").into());
                } else {
                    w.set_error_text("".into());
                    refresh(&w, &mut s);
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh_reader);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        let change = Rc::new(move |duplicate: bool| {
            let Some(w) = weak.upgrade() else { return };
            if installing.load(Ordering::SeqCst) || !writing::make_way(&w) {
                return;
            }
            let mut s = state.borrow_mut();
            let pages = s.selected_organizer_pages();
            if duplicate && pages.is_empty() {
                w.set_error_text(
                    if w.get_rtl() {
                        "حدّد الصفحات أولًا."
                    } else {
                        "Select pages first."
                    }
                    .into(),
                );
                return;
            }
            if duplicate && s.has_marks_to_black_out() {
                w.set_error_text(
                    if w.get_rtl() {
                        "احجب المواضع المحددة أو أزل تحديدها أولًا."
                    } else {
                        "Apply or clear black-out marks first."
                    }
                    .into(),
                );
                return;
            }
            let result = s.keep_selected(|s| {
                if duplicate {
                    s.edit.duplicate_pages(&pages)
                } else {
                    s.edit.reverse_pages(&pages)
                }
            });
            if let Err(err) = result {
                w.set_error_text(err.to_string().into());
            } else {
                w.set_error_text("".into());
                refresh(&w, &mut s);
            }
        });
        let duplicate = Rc::clone(&change);
        win.on_organize_duplicate(move || duplicate(true));
        win.on_organize_reverse(move || change(false));
    }
    // Put files that were read in front of a page, in place of the selection, or on the merge list.
    let take_in: Rc<adding::TakeIn> = {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh_reader);
        Rc::new(
            move |w: &ViewerWindow, adding: &adding::Adding, read: adding::Read| {
                if adding.to.get() != adding::Target::MergeList && !adding::make_way(w) {
                    return;
                }
                let mut s = state.borrow_mut();
                let destination = adding.to.get();
                let res = read.and_then(|items| match destination {
                    adding::Target::Replace => {
                        if s.has_marks_to_black_out() {
                            return Err(if w.get_rtl() {
                                "احجب المواضع المحددة أو أزل تحديدها أولًا."
                            } else {
                                "Apply or clear black-out marks first."
                            }
                            .into());
                        }
                        s.replace_file(items, &adding.targets, w.get_rtl())
                            .map(Some)
                    }
                    adding::Target::Page(at) => {
                        let at = at.min(s.edit.page_count());
                        s.add_pages(at, adding.number, |s| s.insert_files(items, at))
                            .map(Some)
                    }
                    adding::Target::MergeList => s.queue_files(items).map(|()| None),
                    adding::Target::Lost | adding::Target::Closed => {
                        Err(adding::pages_changed(w.get_rtl()).into())
                    }
                });
                match res {
                    Ok(inserted) => {
                        // Dropped files have nothing to do with what is typed in the fields.
                        let (typed, pages) =
                            (w.get_insert_source_path(), w.get_insert_page_range());
                        let name = typed.trim();
                        if adding.range == pages
                            && (name.is_empty() || adding.paths == [PathBuf::from(name)])
                        {
                            w.invoke_mark_insert_inline_applied(typed, pages);
                        }
                        w.set_error_text("".into());
                        if let Some(n) = inserted {
                            refresh(w, &mut s);
                            let said = if destination == adding::Target::Replace {
                                if w.get_rtl() {
                                    "استُبدلت الصفحات."
                                } else {
                                    "Pages replaced."
                                }
                                .to_string()
                            } else {
                                crate::plural::format_inserted_pages(n, w.get_rtl())
                            };
                            w.set_status(said.into());
                        } else {
                            sync_organizer_ui(w, &s);
                        }
                    }
                    Err(err) => {
                        sync_organizer_ui(w, &s);
                        w.set_error_text(err.into());
                    }
                }
            },
        )
    };
    state.borrow_mut().take_in = Some(Rc::downgrade(&take_in));
    waiting::bind(win);
    // Nonnegative positions insert before a page. -1 queues files and -2 replaces pages.
    let add_files = {
        let state = Rc::clone(&state);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        Rc::new(move |range: &slint::SharedString, at: i32| {
            let paths = std::mem::take(&mut state.borrow_mut().chosen);
            let Some(w) = weak.upgrade() else { return };
            if installing.load(Ordering::SeqCst) || paths.is_empty() {
                return;
            }
            if at != -1 && !adding::make_way(&w) {
                return;
            }
            if let Err(err) = files::one_range(&paths, range, w.get_rtl()) {
                sync_organizer_ui(&w, &state.borrow());
                w.set_error_text(err.into());
                return;
            }
            let to = if at == -2 {
                adding::Target::Replace
            } else {
                usize::try_from(at).map_or(adding::Target::MergeList, adding::Target::Page)
            };
            let files = (paths, range.clone(), to);
            adding::start(&w, &state, &installing, take_in.as_ref(), files);
        })
    };
    {
        let state = Rc::clone(&state);
        let add_files = Rc::clone(&add_files);
        let weak = win.as_weak();
        win.on_organize_replace(move |path, range| {
            if state.borrow().selected_pages.is_empty() {
                if let Some(w) = weak.upgrade() {
                    w.set_error_text(
                        if w.get_rtl() {
                            "حدّد الصفحات أولًا."
                        } else {
                            "Select pages first."
                        }
                        .into(),
                    );
                }
                return;
            }
            if !path.trim().is_empty() {
                state.borrow_mut().chosen = vec![PathBuf::from(path.trim())];
                add_files(&range, -2);
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let add_files = Rc::clone(&add_files);
        win.on_organize_insert_from_file(move |path_str, range_str, at_idx| {
            let trimmed = path_str.as_str().trim();
            if !trimmed.is_empty() {
                state.borrow_mut().chosen = vec![PathBuf::from(trimmed)];
                add_files(&range_str, at_idx.max(0));
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let add_files = Rc::clone(&add_files);
        win.on_organize_merge_add(move |path_str, range_str| {
            let trimmed = path_str.as_str().trim();
            if !trimmed.is_empty() {
                state.borrow_mut().chosen = vec![PathBuf::from(trimmed)];
                add_files(&range_str, -1);
            }
        });
    }
    win.on_organize_add_files(move |range_str, at_idx| add_files(&range_str, at_idx));
    {
        let state = Rc::clone(&state);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_organize_merge_move(move |idx, delta| {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            let mut s = state.borrow_mut();
            if s.merge_queue_move(idx.max(0) as usize, delta) {
                if let Some(w) = weak.upgrade() {
                    sync_organizer_ui(&w, &s);
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_organize_merge_remove(move |idx| {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            let mut s = state.borrow_mut();
            if s.merge_queue_remove(idx.max(0) as usize) {
                if let Some(w) = weak.upgrade() {
                    sync_organizer_ui(&w, &s);
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh_reader);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_organize_merge_apply(move || {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            if weak.upgrade().is_some_and(|w| !writing::make_way(&w)) {
                return;
            }
            let mut s = state.borrow_mut();
            let at = s.edit.page_count();
            // After everything that was chosen for the same place.
            let res = s.add_pages(at, u64::MAX, |s| s.merge_queue_apply(at));
            if let Some(w) = weak.upgrade() {
                match res {
                    Ok(n) => {
                        w.set_error_text("".into());
                        let marked = s.has_marks_to_black_out();
                        refresh(&w, &mut s);
                        if marked == s.has_marks_to_black_out() {
                            let said = crate::plural::format_merged_pages(n, w.get_rtl());
                            w.set_status(said.into());
                        }
                    }
                    Err(err) => {
                        sync_organizer_ui(&w, &s);
                        w.set_error_text(format!("{err}").into());
                    }
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh_reader);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        let resize = win.global::<PaperResize>();
        resize.set_problem(Default::default());
        resize.on_apply(move |request| {
            let Some(w) = weak.upgrade() else { return };
            if installing.load(Ordering::SeqCst) || !w.get_can_save() || !writing::make_way(&w) {
                return;
            }
            let mut s = state.borrow_mut();
            let ui = w.global::<PaperResize>();
            let paper = match request.preset {
                0 => PageSize::A4,
                1 => PageSize::A3,
                2 => PageSize::A5,
                3 => PageSize::Letter,
                4 => PageSize::Legal,
                _ => PageSize::Custom(request.wide as f32, request.tall as f32),
            };
            let spec = wathaeq_core::ResizeSpec {
                paper,
                margins: [request.left, request.top, request.right, request.bottom].map(|v| v as f32),
                center: request.center,
                scale: request.scale,
            };
            let targets: Vec<_> = if request.all {
                (0..s.edit.page_count()).collect()
            } else {
                s.selected_pages.iter().copied().collect()
            };
            match s.edit.resize_pages(&targets, spec) {
                Ok(()) => {
                    ui.set_problem(Default::default());
                    ui.set_open(false);
                    w.set_error_text(Default::default());
                    refresh(&w, &mut s);
                    let done = if w.get_rtl() { "تم تغيير حجم الصفحات" } else { "Pages resized" };
                    w.set_status(done.into());
                }
                Err(err) => {
                    let message = match (err, w.get_rtl()) {
                        (Error::EncryptionUnsupported(_), true) => "أنشئ نسخة غير مشفّرة قبل تغيير حجم الورق.",
                        (Error::EncryptionUnsupported(_), false) => "Make an unencrypted copy before resizing.",
                        (_, true) => "تعذّر تغيير الحجم. تحقّق من الأبعاد والهوامش أو فعّل ملاءمة المحتوى.",
                        (_, false) => "Could not resize. Check dimensions and margins or enable scaling to fit.",
                    };
                    ui.set_problem(message.into());
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh_reader);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_organize_crop_margins(move |margin_pt| {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            if weak.upgrade().is_some_and(|w| !writing::make_way(&w)) {
                return;
            }
            let mut s = state.borrow_mut();
            let res = s.organize_crop_margins(margin_pt);
            if let Some(w) = weak.upgrade() {
                if let Err(err) = res {
                    sync_organizer_ui(&w, &s);
                    w.set_error_text(format!("{err}").into());
                } else {
                    w.set_error_text("".into());
                    refresh(&w, &mut s);
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh_reader);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_organize_crop_rect(move |left, top, right, bottom| {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            if weak.upgrade().is_some_and(|w| !writing::make_way(&w)) {
                return;
            }
            let mut s = state.borrow_mut();
            let res = s.organize_crop_rect(left, top, right, bottom);
            if let Some(w) = weak.upgrade() {
                if let Err(err) = res {
                    sync_organizer_ui(&w, &s);
                    w.set_error_text(format!("{err}").into());
                } else {
                    w.set_error_text("".into());
                    refresh(&w, &mut s);
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh_reader);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_organize_set_labels(move |style_idx, prefix| {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            if weak.upgrade().is_some_and(|w| !writing::make_way(&w)) {
                return;
            }
            let mut s = state.borrow_mut();
            let res = s.organize_set_labels(style_idx, prefix.to_string());
            if let Some(w) = weak.upgrade() {
                if let Err(err) = res {
                    sync_organizer_ui(&w, &s);
                    w.set_error_text(format!("{err}").into());
                } else {
                    w.invoke_mark_label_inline_applied(prefix.clone());
                    w.set_error_text("".into());
                    refresh(&w, &mut s);
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh_reader);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_organize_undo(move || {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            // Words still in the comment editor are the newest change.
            if let Some(w) = weak.upgrade() {
                if writing::is_stuck(&w) {
                    return;
                }
                w.invoke_finish_typing();
            }
            let mut s = state.borrow_mut();
            if s.organize_undo() {
                if let Some(w) = weak.upgrade() {
                    refresh(&w, &mut s);
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh_reader);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_organize_redo(move || {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            // Words still in the comment editor are the newest change.
            if let Some(w) = weak.upgrade() {
                if writing::is_stuck(&w) {
                    return;
                }
                w.invoke_finish_typing();
            }
            let mut s = state.borrow_mut();
            if s.organize_redo() {
                if let Some(w) = weak.upgrade() {
                    refresh(&w, &mut s);
                }
            }
        });
    }
    watermark::wire(win, &state, &refresh_reader);
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh_reader);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_organize_apply_watermark(move |text, opacity, angle, behind, tile| {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            if weak.upgrade().is_some_and(|w| !writing::make_way(&w)) {
                return;
            }
            let mut s = state.borrow_mut();
            let res = s.organize_apply_watermark(text.to_string(), opacity, angle, behind, tile);
            if let Some(w) = weak.upgrade() {
                match res {
                    Ok(()) => {
                        w.invoke_mark_watermark_inline_applied(text.clone());
                        w.set_error_text("".into());
                        refresh(&w, &mut s);
                        let rtl_now = w.get_rtl();
                        w.set_status(
                            if rtl_now {
                                "أُضيفت العلامة المائية. لم تُحفظ بعد."
                            } else {
                                "Watermark added. Changes haven't been saved yet."
                            }
                            .into(),
                        );
                    }
                    Err(err) => {
                        sync_organizer_ui(&w, &s);
                        w.set_error_text(format!("{err}").into());
                    }
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh_reader);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_organize_apply_bates(move |prefix, start| {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            if weak.upgrade().is_some_and(|w| !writing::make_way(&w)) {
                return;
            }
            let mut s = state.borrow_mut();
            let res = s.organize_apply_bates(prefix.to_string(), start.max(1) as u64);
            if let Some(w) = weak.upgrade() {
                match res {
                    Ok(()) => {
                        w.invoke_mark_bates_inline_applied(prefix.clone());
                        w.set_error_text("".into());
                        refresh(&w, &mut s);
                        let rtl_now = w.get_rtl();
                        w.set_status(
                            if rtl_now {
                                "طُبّق ترقيم بيتس. لم يُحفظ بعد."
                            } else {
                                "Bates numbering staged"
                            }
                            .into(),
                        );
                    }
                    Err(err) => {
                        sync_organizer_ui(&w, &s);
                        w.set_error_text(format!("{err}").into());
                    }
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh_reader);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_organize_strip_overlays(move || {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            if weak.upgrade().is_some_and(|w| !writing::make_way(&w)) {
                return;
            }
            let mut s = state.borrow_mut();
            let res = s.organize_strip_overlays();
            if let Some(w) = weak.upgrade() {
                match res {
                    Ok(()) => {
                        w.set_error_text("".into());
                        refresh(&w, &mut s);
                        let rtl_now = w.get_rtl();
                        w.set_status(
                            if rtl_now {
                                "أُزيلت الطبقات المضافة."
                            } else {
                                "Staged overlays cleared"
                            }
                            .into(),
                        );
                    }
                    Err(err) => {
                        sync_organizer_ui(&w, &s);
                        w.set_error_text(format!("{err}").into());
                    }
                }
            }
        });
    }
    let can_save = save_sink.is_some();
    let save: markup::Saver = {
        let state = Rc::clone(&state);
        Rc::new(move |w: &ViewerWindow, compact, allow_decrypt| {
            let mode = if compact {
                SaveMode::Compact
            } else {
                SaveMode::Incremental
            };
            let mut done = false;
            w.global::<CloseQuestion>().set_unread(false);
            if let Some(sink) = &save_sink {
                update::take_saved_as();
                let mut s = state.borrow_mut();
                // A file with a password is always written anew.
                let compact = compact || s.edit.protection().is_some();
                let mut unclear = false;
                let written = s
                    .save_edited_checked(SaveOptions {
                        mode,
                        allow_decrypt,
                    })
                    .map_err(|err| format!("{err}"))
                    .and_then(|new| {
                        unclear = new.unclear;
                        sink(new.bytes, compact, s.contributing_paths())
                    });
                match written {
                    Ok(msg) => {
                        // Clear dirty ONLY after durable persistence succeeds!
                        s.mark_saved();
                        done = true;
                        // The tab is the file from Save As, and goes along when a later save had
                        // to take another name.
                        let tabs = updater_binding.tabs.borrow().upgrade();
                        let mut moved = None;
                        if let Some(file) = update::take_saved_as() {
                            moved = tabs.filter(|tabs| tabs.path().as_ref() == Some(&file));
                            if moved.is_some() {
                                s.renamed(tabs::name(&file));
                                w.set_doc_title(s.title().into());
                            }
                            protect::after_save(
                                w,
                                &file,
                                s.edit
                                    .protection()
                                    .is_some_and(wathaeq_core::Protection::asks_to_open),
                            );
                            updater_binding.document_is(file);
                        }
                        sync_organizer_ui(w, &s);
                        w.set_error_text("".into());
                        w.global::<CloseQuestion>().set_unread(unclear);
                        let more = unclear.then(|| parts::UNCLEAR[usize::from(w.get_rtl())]);
                        s.unread = more.map(|more| format!("{msg} {more}"));
                        w.set_status(s.unread.clone().unwrap_or(msg).into());
                        drop(s);
                        if let Some(tabs) = moved {
                            tabs.refresh();
                        }
                    }
                    Err(err) => w.set_error_text(err.into()),
                }
            }
            w.invoke_save_requested(compact);
            done
        })
    };
    layout::bind(win, &state);
    places::bind(win, &state);
    content::bind(win, &state, &refresh_reader, &installing_flag, can_save);
    links::bind(win, &state, &refresh_reader, &installing_flag, can_save);
    bookmarks::bind(win, &state, &refresh_reader, &installing_flag, can_save);
    numbering::bind(win, &state, &refresh_reader, &installing_flag);
    read::bind(win, &state);
    properties::bind(win, &state, can_save);
    workflows::bind(win, &state, can_save, &active_exports);
    speech::bind(win, &state);
    protect::bind(win, &state, &installing_flag, can_save);
    redact::bind(win, &state, &installing_flag);
    markup::bind(
        win,
        markup::Parts {
            state: Rc::clone(&state),
            refresh: Rc::clone(&refresh_reader),
            installing: Arc::clone(&installing_flag),
            save,
        },
        can_save,
    );
    let pending_export: Rc<RefCell<Option<PendingExport>>> = Rc::default();
    {
        let pending = Rc::clone(&pending_export);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.global::<ExportQuestion>().on_answer(move |answer| {
            let start = pending.borrow_mut().take();
            let Some(w) = weak.upgrade() else { return };
            w.global::<ExportQuestion>().set_open(false);
            w.invoke_focus_viewer();
            if answer == ExportAnswer::Cancel || installing.load(Ordering::SeqCst) {
                return;
            }
            if let Some(start) = start {
                start(answer == ExportAnswer::Replace);
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let export_gen = Rc::clone(&export_gen);
        let export_cancel = Rc::clone(&export_cancel);
        let export_write_lock = Arc::clone(&export_write_lock);
        let export_done_tx = export_done_tx.clone();
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        let active_exports = Arc::clone(&active_exports);
        win.on_organize_export_images(move |fmt, dpi, transparent, grayscale| {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            if let Some(w) = weak.upgrade() {
                // The pictures would lack these words.
                if writing::is_stuck(&w) {
                    return;
                }
                w.invoke_finish_typing();
            }
            let format = match fmt {
                1 => ImageFormat::Jpeg,
                2 => ImageFormat::WebP,
                _ => ImageFormat::Png,
            };
            if let Some(sink) = &export_sink {
                let mut s = state.borrow_mut();
                if let Err(err) = s.sync_live_document() {
                    if let Some(w) = weak.upgrade() {
                        w.set_error_text(format!("{err}").into());
                    }
                    return;
                }
                let doc_arc = Arc::clone(s.document());
                let inputs = s.contributing_paths().to_vec();
                let pages: Option<Vec<usize>> = if s.selected_pages.is_empty() {
                    None
                } else {
                    Some(
                        s.selected_pages
                            .iter()
                            .copied()
                            .filter(|&p| p < doc_arc.page_count())
                            .collect(),
                    )
                };
                let numbers: Vec<i32> = match &pages {
                    Some(pages) => pages.iter().map(|&p| p as i32).collect(),
                    None => (0..doc_arc.page_count() as i32).collect(),
                };
                let start: PendingExport = {
                    let sink = Arc::clone(sink);
                    let export_cancel = Rc::clone(&export_cancel);
                    let export_gen = Rc::clone(&export_gen);
                    let active_exports = Arc::clone(&active_exports);
                    let write_lock = Arc::clone(&export_write_lock);
                    let tx = export_done_tx.clone();
                    let weak = weak.clone();
                    Box::new(move |replace| {
                        let rtl = weak.upgrade().is_some_and(|w| w.get_rtl());
                        let target = ExportTarget {
                            inputs,
                            replace,
                            rtl,
                        };
                        if let Some(prev) = export_cancel.borrow_mut().take() {
                            prev.store(true, Ordering::Relaxed);
                        }
                        let my_gen = {
                            let mut g = export_gen.borrow_mut();
                            *g = g.wrapping_add(1);
                            *g
                        };
                        let cancel = Arc::new(AtomicBool::new(false));
                        *export_cancel.borrow_mut() = Some(Arc::clone(&cancel));

                        if let Some(w) = weak.upgrade() {
                            let rtl_now = w.get_rtl();
                            w.set_error_text("".into());
                            w.set_status(
                                if rtl_now {
                                    "جارٍ تصدير الصفحات في الخلفية…"
                                } else {
                                    "Exporting pages in background…"
                                }
                                .into(),
                            );
                        }

                        let flight_guard = ExportFlightGuard::enter(active_exports, &cancel);

                        flight_guard.track(Some(
                            pages
                                .as_ref()
                                .map_or_else(|| doc_arc.page_count(), Vec::len),
                        ));
                        let weak_bg = weak.clone();
                        let opts = ImageExportOptions {
                            format,
                            dpi: dpi.clamp(72, 600) as u16,
                            transparent_bg: transparent,
                            grayscale,
                            ..Default::default()
                        };
                        let spawn_res = std::thread::Builder::new()
                            .name("wathaeq-export".to_string())
                            .spawn(move || {
                                let flight = flight_guard;
                                let mut saved_paths: Vec<String> = Vec::new();
                                let res = export_pages_to_images_with(
                                    &doc_arc,
                                    pages.as_deref(),
                                    opts,
                                    &cancel,
                                    |img| {
                                        let _guard = write_lock.lock().map_err(|_| {
                                            Error::InvalidPdf(
                                                "export writer lock poisoned".to_string(),
                                            )
                                        })?;
                                        if cancel.load(Ordering::Relaxed) {
                                            return Err(Error::Cancelled);
                                        }
                                        let dest = sink(img, &target).map_err(Error::InvalidPdf)?;
                                        flight.written();
                                        if !dest.is_empty() {
                                            saved_paths.push(dest);
                                        }
                                        Ok(())
                                    },
                                )
                                .map(|summary| (summary, saved_paths))
                                .map_err(|e| format!("{e}"));
                                if res.is_err() {
                                    flight.failed();
                                }
                                let _ = tx.send(ExportOutcome {
                                    gen: my_gen,
                                    result: res,
                                });
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(w) = weak_bg.upgrade() {
                                        w.invoke_drain_export();
                                    }
                                });
                            });
                        if let Err(err) = spawn_res {
                            if let Some(w) = weak.upgrade() {
                                w.set_error_text(
                                    format!("Could not start background export: {err}").into(),
                                );
                            }
                        }
                    })
                };
                drop(s);
                let Some(w) = weak.upgrade() else { return };
                let question = w.global::<ExportQuestion>();
                let taken = question.invoke_taken(
                    Rc::new(VecModel::from(numbers)).into(),
                    format.extension().into(),
                );
                if taken > 0 {
                    *pending_export.borrow_mut() = Some(start);
                    question.set_open(true);
                } else {
                    pending_export.borrow_mut().take();
                    question.set_open(false);
                    start(false);
                }
            }
            if let Some(w) = weak.upgrade() {
                w.invoke_export_images_requested(fmt, dpi, transparent, grayscale);
            }
        });
    }

    Ok(())
}

fn read_bounded_local_file(path: &std::path::Path, limits: Limits) -> Result<Vec<u8>> {
    read_in_steps(path, limits, || {})
}

/// The same, and call `arrived` whenever the drive has answered.
fn read_in_steps(
    path: &std::path::Path,
    limits: Limits,
    mut arrived: impl FnMut(),
) -> Result<Vec<u8>> {
    read_until(path, limits, || {
        arrived();
        Ok(())
    })
}

fn read_until(
    path: &std::path::Path,
    limits: Limits,
    mut proceed: impl FnMut() -> Result<()>,
) -> Result<Vec<u8>> {
    use std::io::Read;
    const STEP: u64 = 256 * 1024;
    let file = std::fs::File::open(path)
        .map_err(|e| Error::InvalidPdf(format!("failed to open source file: {e}")))?;
    if let Ok(meta) = file.metadata() {
        if meta.len() > limits.max_input_bytes as u64 {
            return Err(Error::InputTooLarge {
                actual: usize::try_from(meta.len()).unwrap_or(usize::MAX),
                limit: limits.max_input_bytes,
            });
        }
    }
    let mut buf = Vec::new();
    let max_read = (limits.max_input_bytes as u64).saturating_add(1);
    proceed()?;
    let mut file = file.take(max_read);
    while (&mut file)
        .take(STEP)
        .read_to_end(&mut buf)
        .map_err(|e| Error::InvalidPdf(format!("failed to read source file: {e}")))?
        > 0
    {
        proceed()?;
        #[cfg(feature = "test-probe")]
        drives::hold(path);
    }
    if buf.len() > limits.max_input_bytes {
        return Err(Error::InputTooLarge {
            actual: buf.len(),
            limit: limits.max_input_bytes,
        });
    }
    Ok(buf)
}

fn sync_organizer_ui(win: &ViewerWindow, session: &Session) {
    win.set_organizer_cards(Rc::new(VecModel::from(session.organizer_cards())).into());
    win.set_selected_count(session.selected_pages.len() as i32);
    let preview_idx = session
        .selected_pages
        .iter()
        .next()
        .copied()
        .unwrap_or(0)
        .min(session.edit.page_count().saturating_sub(1));
    win.set_preview_page_index(preview_idx as i32);
    let merge_labels: Vec<slint::SharedString> = session
        .merge_queue
        .iter()
        .map(|m| match &m.pages {
            Some(sel) => format!("{} ({}p)", m.label, sel.len()).into(),
            None => m.label.clone().into(),
        })
        .collect();
    win.set_merge_sources(Rc::new(VecModel::from(merge_labels)).into());
    win.set_dirty(session.edit.is_dirty());
    win.set_doc_encrypted(session.edit.requires_decrypt_consent());
    smaller::sync(win, session);
    sanitize::sync(win, session);
    win.set_can_undo(session.edit.can_undo());
    win.set_can_redo(session.edit.can_redo());
    #[cfg(not(target_arch = "wasm32"))]
    signatures::sync(win, session);
    TabSet::changed(win);
}

/// How many signatures were checked, and how many of them hold or do not hold.
struct Tally {
    total: usize,
    valid: usize,
    invalid: usize,
}

/// What the shield says.
fn show_security(win: &ViewerWindow, session: &Session) {
    let (alert, label, summary) = session.security_display(win.get_rtl());
    win.set_security_alert(alert);
    win.set_security_state(session.security_state());
    win.set_security_label(label.into());
    win.set_security_summary(summary.into());
}

#[cfg(test)]
mod queue_and_cache_tests {
    use super::*;

    #[test]
    fn cancelled_in_flight_job_can_be_re_enqueued_immediately_and_evicted_page_reloads() {
        let mut reqs = Requests::default();
        let k0 = RenderKey::new(0, 1.0, false, RenderOptions::default());

        assert!(reqs.request(k0));
        assert!(!reqs.request(k0));

        let (g0, started, stop0) = reqs.start().expect("job starts");
        assert_eq!(started, k0);
        assert!(
            !reqs.request(k0),
            "active non-cancelled in-flight job coalesces"
        );

        // Scroll away cancels in-flight job; returning BEFORE worker retires it MUST re-enqueue!
        reqs.prune_offscreen(&[10]);
        assert!(stop0.load(Ordering::Relaxed));
        assert!(
            reqs.request(k0),
            "revisiting a page whose in-flight render was cancelled must re-enqueue immediately"
        );

        reqs.finish(g0, k0);
        let (g1, started2, _stop1) = reqs.start().expect("re-enqueued job starts");
        assert_eq!(started2, k0);
        reqs.finish(g1, k0);

        // After normal completion + LRU eviction, revisiting re-enqueues cleanly.
        assert!(reqs.request(k0));
    }

    #[test]
    fn scale_quantizes_downward_and_lru_cache_strictly_obeys_budget() {
        // 0.1874 * 64 = 11.9936 -> must floor to 11/64 (0.171875), never round up to 12/64!
        let k = RenderKey::new(0, 0.1874, true, RenderOptions::default());
        assert!(
            k.scale() <= 0.1874,
            "scale must quantize downward: {}",
            k.scale()
        );

        let mut cache = LruCache::new(400);
        let make_px = |w: u32, h: u32| SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
        let k0 = RenderKey::new(0, 1.0, false, RenderOptions::default());
        let k1 = RenderKey::new(1, 1.0, false, RenderOptions::default());
        let k2 = RenderKey::new(2, 1.0, false, RenderOptions::default());

        assert!(!cache.insert(k0, make_px(20, 20), false, &[0]));
        assert_eq!(cache.used_bytes(), 0);

        assert!(cache.insert(k0, make_px(10, 5), false, &[0]));
        assert!(cache.insert(k1, make_px(10, 5), false, &[0]));
        assert_eq!(cache.used_bytes(), 400);

        assert!(cache.insert(k2, make_px(10, 5), false, &[0]));
        assert!(cache.used_bytes() <= 400);
        assert!(
            cache.get(k0).is_some(),
            "pinned visible page 0 must stay resident"
        );
        assert!(cache.get(k1).is_none(), "unpinned page 1 should be evicted");
        assert!(cache.get(k2).is_some());
    }

    #[test]
    fn offscreen_pruning_drops_distant_pages_and_keeps_neighbors_and_thumbs() {
        let mut reqs = Requests::default();
        let k0 = RenderKey::new(0, 1.0, false, RenderOptions::default());
        let k5 = RenderKey::new(5, 1.0, false, RenderOptions::default());
        let k6 = RenderKey::new(6, 1.0, false, RenderOptions::default());
        let kt0 = RenderKey::new(0, 0.2, true, RenderOptions::default());
        reqs.request(k0);
        reqs.request(k5);
        reqs.request(k6);
        reqs.request(kt0);

        reqs.prune_offscreen(&[5]);
        let mut popped = Vec::new();
        while let Some((_, k, _)) = reqs.start() {
            popped.push(k);
        }
        assert!(!popped.contains(&k0));
        assert!(popped.contains(&k5));
        assert!(popped.contains(&k6));
        assert!(popped.contains(&kt0));
    }

    #[test]
    fn cached_raster_hit_updates_desired_key_cancels_stale_job_and_evicts_stale_scale_first() {
        let mut reqs = Requests::default();
        let k_a = RenderKey::new(0, 1.0, false, RenderOptions::default());
        let k_b = RenderKey::new(0, 2.0, false, RenderOptions::default());

        // Zoom A -> B (B starts in-flight) -> return to cached A.
        assert!(reqs.request(k_b));
        let (_g, started_b, stop_b) = reqs.start().expect("B starts");
        assert_eq!(started_b, k_b);
        assert!(reqs.is_desired(k_b));

        reqs.mark_satisfied(k_a);
        assert!(
            stop_b.load(Ordering::Relaxed),
            "returning to cached A must cancel stale in-flight B"
        );
        assert!(
            reqs.is_desired(k_a),
            "desired key must update to A on cache hit"
        );
        assert!(
            !reqs.is_desired(k_b),
            "stale B must fail desired check if it finishes"
        );

        // Stale scale of pinned visible page 0 must be evicted before current scale of visible page 1.
        let mut cache = LruCache::new(400);
        let make_px = |w: u32, h: u32| SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
        let p0_old = RenderKey::new(0, 1.0, false, RenderOptions::default());
        let p1_cur = RenderKey::new(1, 2.0, false, RenderOptions::default());
        let p0_cur = RenderKey::new(0, 2.0, false, RenderOptions::default());
        assert!(cache.insert(p1_cur, make_px(10, 5), false, &[0, 1]));
        assert!(cache.insert(p0_old, make_px(10, 5), false, &[0, 1]));
        // Now insert p0_cur (scale 2.0) when budget is full: p0_old (stale scale 1.0) must be evicted,
        // NOT p1_cur (current scale 2.0)!
        assert!(cache.insert(p0_cur, make_px(10, 5), false, &[0, 1]));
        assert!(cache.get(p0_old).is_none(), "stale scale must evict first");
        assert!(
            cache.get(p1_cur).is_some(),
            "current scale of visible page must remain"
        );
        assert!(cache.get(p0_cur).is_some());
    }

    #[test]
    fn round3_render_queue_state_epoch_prevents_stale_doc_dequeue_and_rejects_old_outcomes() {
        use wathaeq_core::{PdfBuilder, PdfVal};

        let make_doc = || {
            let mut b = PdfBuilder::new();
            let cat = b.alloc_id();
            let pages = b.alloc_id();
            let p = b.alloc_id();
            b.set_object(
                p,
                PdfVal::Dict(vec![
                    (b"Type".to_vec(), PdfVal::name(b"Page")),
                    (b"Parent".to_vec(), PdfVal::obj_ref(pages)),
                    (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 100.0, 100.0)),
                ]),
            );
            b.set_object(
                pages,
                PdfVal::Dict(vec![
                    (b"Type".to_vec(), PdfVal::name(b"Pages")),
                    (b"Kids".to_vec(), PdfVal::Array(vec![PdfVal::obj_ref(p)])),
                    (b"Count".to_vec(), PdfVal::Int(1)),
                ]),
            );
            b.set_object(
                cat,
                PdfVal::Dict(vec![
                    (b"Type".to_vec(), PdfVal::name(b"Catalog")),
                    (b"Pages".to_vec(), PdfVal::obj_ref(pages)),
                ]),
            );
            b.set_catalog_id(cat);
            Arc::new(
                Document::open(
                    b.finish_compact(Limits::standalone()).unwrap(),
                    Limits::standalone(),
                )
                .unwrap(),
            )
        };

        let mut q = RenderQueueState::new(make_doc());
        let k0 = RenderKey::new(0, 1.0, false, RenderOptions::default());
        assert!(q.reqs.request(k0));
        let (ep0, gen0, started0, stop0) = q.start_for_epoch(0).expect("epoch 0 job starts");
        assert_eq!(ep0, 0);
        assert_eq!(started0, k0);

        // Organizer edit advances document atomically -> cancels epoch-0 job and bumps epoch to 1!
        let ep1 = q.advance_doc(make_doc());
        assert_eq!(ep1, 1);
        assert!(stop0.load(Ordering::Relaxed));

        // Enqueue a new request under epoch 1: a worker still holding `cached_epoch = 0` MUST NOT
        // dequeue it!
        assert!(q.reqs.request(k0));
        assert!(
            q.start_for_epoch(0).is_none(),
            "worker on stale epoch 0 must never pop epoch 1 requests"
        );
        // Outcomes stamped with epoch 0 MUST be rejected even if the same RenderKey is desired in epoch 1!
        assert!(!q.accepts_outcome(ep0, gen0, Some(k0)));
        assert!(!q.accepts_outcome(ep0, q.reqs.generation(), Some(k0)));

        // Worker refreshed to epoch 1 dequeues and completes cleanly!
        let (ep_live, gen_live, started1, _) = q.start_for_epoch(1).expect("epoch 1 job starts");
        assert_eq!(ep_live, 1);
        assert_eq!(started1, k0);
        assert!(q.accepts_outcome(ep_live, gen_live, Some(k0)));
    }
}
