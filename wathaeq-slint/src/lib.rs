// SPDX-License-Identifier: MPL-2.0
//! Embeddable Slint 1.19.1 component and background-rendered `Session` for Wathaeq.
//!
//! No desktop `winit` dependency is forced here, so both **Bareed Desktop** and
//! **Bareed Mobile** can embed `WathaeqViewer` cleanly. The viewer's chrome uses the shared Maktab
//! design tokens from Maktab-Kit, so a host compiles `ui/viewer.slint` with the kit as its
//! `maktab-kit` library; the standalone `ViewerWindow` (`ui/app.slint`, compiled by `build.rs`)
//! adds the kit's title bar.
//!
//! `#![deny(unsafe_code)]` is used instead of `forbid` solely because the generated
//! `slint::slint!` macro emits `#[allow(unsafe_code)]` inside its internal VTable glue.

#![deny(unsafe_code)]

pub mod plural;
pub mod update;

use slint::{ComponentHandle, Image, Model, Rgba8Pixel, SharedPixelBuffer, VecModel};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use wathaeq_core::{
    classify_link, export_comments_markdown, find_matches, parse_page_list_ordered,
    parse_page_selection, AnnotationKind, AtomicInsertSource, BatesConfig, CropSpec, Document,
    EditSession, Error, ImageFormat, Limits, LinkClass, LinkTarget, OverlayLayer,
    OverlayPlacement, PageInfo, PageLabelRange, PageLabelStyle, PageSize, Rect, Result, SaveMode,
    SaveOptions, SearchMatch, WatermarkConfig, WatermarkContent,
};
use wathaeq_render::{
    export_pages_to_images, export_pages_to_images_with, render_checked_with_cache,
    ExportedPageImage, ImageExportOptions, ImageExportSummary, RenderCache, RenderOptions,
    Rendered,
};

pub use wathaeq_render::{PARTIAL_NOTICE, PARTIAL_NOTICE_AR};

slint::include_modules!();

/// Page cache cap (96 MiB, matching `Nosos`).
const PAGE_CACHE_BYTES: usize = 96 * 1024 * 1024;
/// Thumbnail cache cap (12 MiB, matching `Nosos`).
const THUMB_CACHE_BYTES: usize = 12 * 1024 * 1024;

type Pixels = SharedPixelBuffer<Rgba8Pixel>;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct RenderKey {
    page: usize,
    scale_q: u32,
    thumbnail: bool,
    rotation: u16,
    invert_paper: bool,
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

    fn start_for_epoch(&mut self, cached_epoch: u64) -> Option<(u64, u64, RenderKey, Arc<AtomicBool>)> {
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

struct SearchOutcome {
    gen: u64,
    query: String,
    matches: Vec<SearchMatch>,
    capped: bool,
    backward: bool,
}

/// Interactive state bridging a `Document` with `WathaeqViewer`.
pub struct Session {
    doc: Arc<Document>,
    edit: EditSession,
    doc_revision: u64,
    selected_pages: BTreeSet<usize>,
    organizer_anchor: Option<usize>,
    merge_queue: Vec<MergeQueueItem>,
    contributing_paths: Vec<PathBuf>,
    title: String,
    options: RenderOptions,
    page_cache: LruCache,
    thumb_cache: LruCache,
    selection: Option<(usize, usize, usize)>,
    selection_anchor: Option<(usize, usize)>,
    matches: Vec<SearchMatch>,
    matches_capped: bool,
    active_match: Option<usize>,
    last_query: String,
    visible_pages: Vec<usize>,
    partial_pages: HashMap<usize, bool>,
    collapsed_outline: HashSet<usize>,
    comment_filter: String,
}

impl Session {
    /// Open a PDF document from raw bytes under `Limits::attachment()`.
    pub fn open(bytes: Vec<u8>) -> Result<Self> {
        Self::open_with_limits(bytes, Limits::attachment(), String::new())
    }

    /// Open a PDF document with explicit `limits` and display filename/title.
    pub fn open_with_limits(bytes: Vec<u8>, limits: Limits, filename: String) -> Result<Self> {
        let doc = Arc::new(Document::open(bytes.clone(), limits)?);
        Ok(Self::from_document(doc, bytes, filename))
    }

    /// Open a password-protected or unprotected PDF document with explicit `password` and `limits`.
    pub fn open_with_password(
        bytes: Vec<u8>,
        password: &str,
        limits: Limits,
        filename: String,
    ) -> Result<Self> {
        let doc = Arc::new(Document::open_with_password(bytes.clone(), password, limits)?);
        Ok(Self::from_document(doc, bytes, filename))
    }

    fn from_document(doc: Arc<Document>, bytes: Vec<u8>, filename: String) -> Self {
        let edit = EditSession::from_document(Arc::clone(&doc), bytes);
        let doc_revision = edit.revision();
        let title = doc
            .metadata()
            .title
            .clone()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(filename);
        Self {
            doc,
            edit,
            doc_revision,
            selected_pages: BTreeSet::new(),
            organizer_anchor: None,
            merge_queue: Vec::new(),
            contributing_paths: Vec::new(),
            title,
            options: RenderOptions::default(),
            page_cache: LruCache::new(PAGE_CACHE_BYTES),
            thumb_cache: LruCache::new(THUMB_CACHE_BYTES),
            selection: None,
            selection_anchor: None,
            matches: Vec::new(),
            matches_capped: false,
            active_match: None,
            last_query: String::new(),
            visible_pages: vec![0],
            partial_pages: HashMap::new(),
            collapsed_outline: HashSet::new(),
            comment_filter: String::new(),
        }
    }

    /// Synchronize the live reader/export `Document` snapshot with `EditSession` whenever edits
    /// (reorder, delete, rotate, insert, crop, labels, overlays, undo/redo) changed the revision.
    ///
    /// Returns `Ok(true)` if `self.doc` was refreshed and caches were invalidated.
    pub fn sync_live_document(&mut self) -> Result<bool> {
        let rev = self.edit.revision();
        if rev == self.doc_revision {
            return Ok(false);
        }
        let bytes = self.edit.save_bytes_with_options(SaveOptions {
            mode: SaveMode::Compact,
            allow_decrypt: true,
        })?;
        let new_doc = Arc::new(Document::open(bytes, self.edit.limits())?);
        let new_count = new_doc.page_count();
        self.doc = new_doc;
        self.doc_revision = rev;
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
            self.contributing_paths.push(path);
        }
    }

    /// Insert pages from another PDF byte buffer at `at` (clamped to `0..=page_count`).
    pub fn organize_insert_pdf_bytes(
        &mut self,
        bytes: Vec<u8>,
        password: &str,
        pages: Option<&[usize]>,
        at: usize,
    ) -> Result<usize> {
        let src = Arc::new(Document::open_with_password(
            bytes,
            password,
            self.edit.limits(),
        )?);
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
        let min_queued_pages: usize = items
            .iter()
            .fold(0usize, |acc, item| {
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
                let doc = match Document::open_with_password(
                    item.bytes.to_vec(),
                    &item.password,
                    limits,
                ) {
                    Ok(d) => Arc::new(d),
                    Err(err) => {
                        self.merge_queue = items;
                        return Err(err);
                    }
                };
                let add_n = item.pages.as_ref().map_or_else(|| doc.page_count(), Vec::len);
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
        self.edit.add_overlay(OverlayLayer::Watermark(WatermarkConfig {
            content: WatermarkContent::Text {
                text,
                font_size: 52.0,
                color: [0.45, 0.45, 0.45],
            },
            angle_deg: angle_deg as f32,
            opacity: opacity.clamp(0.05, 1.0),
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

    /// Undo the last organizer edit, clamping selected page indices safely.
    pub fn organize_undo(&mut self) -> bool {
        let changed = self.edit.undo();
        if changed {
            let max = self.edit.page_count();
            self.selected_pages.retain(|&p| p < max);
            if let Some(a) = self.organizer_anchor {
                if a >= max {
                    self.organizer_anchor = None;
                }
            }
        }
        changed
    }

    /// Redo the last undone organizer edit, clamping selected page indices safely.
    pub fn organize_redo(&mut self) -> bool {
        let changed = self.edit.redo();
        if changed {
            let max = self.edit.page_count();
            self.selected_pages.retain(|&p| p < max);
            if let Some(a) = self.organizer_anchor {
                if a >= max {
                    self.organizer_anchor = None;
                }
            }
        }
        changed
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

    /// Access the underlying `Document`.
    pub fn document(&self) -> &Arc<Document> {
        &self.doc
    }

    /// Display title (metadata title or filename fallback).
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Current render options (rotation, night paper).
    pub fn render_options(&self) -> RenderOptions {
        self.options
    }

    /// Currently selected page index, if any.
    pub fn selection_page(&self) -> Option<usize> {
        self.selection.map(|(p, _, _)| p)
    }

    /// Update view-only rotation (`0`, `90`, `180`, `270`), clearing cached bitmaps and partial flags.
    pub fn set_rotation(&mut self, rotation: u16) {
        let norm = rotation % 360;
        if self.options.rotation != norm {
            self.options.rotation = norm;
            self.page_cache.clear();
            self.thumb_cache.clear();
            self.partial_pages.clear();
        }
    }

    /// Toggle night-reading paper inversion, clearing cached bitmaps and partial flags.
    pub fn set_invert_paper(&mut self, invert: bool) {
        if self.options.invert_paper != invert {
            self.options.invert_paper = invert;
            self.page_cache.clear();
            self.thumb_cache.clear();
            self.partial_pages.clear();
        }
    }

    /// Compute cumulative page metrics in points (accounting for current view rotation).
    pub fn page_metrics(&self) -> Vec<PageMetrics> {
        let swap = matches!(self.options.rotation, 90 | 270);
        let mut offset = 0.0f32;
        let mut out = Vec::with_capacity(self.doc.page_count());
        for p in self.doc.pages() {
            let (w, h) = if swap {
                (p.height, p.width)
            } else {
                (p.width, p.height)
            };
            out.push(PageMetrics { w, h, offset });
            offset += h;
        }
        out
    }

    /// Widest rotated page width across the document (for mixed-width fit & horizontal panning).
    pub fn max_page_width(&self) -> f32 {
        self.page_metrics()
            .iter()
            .map(|m| m.w)
            .fold(1.0f32, f32::max)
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
        let key = RenderKey::new(page, bounded_scale, thumbnail, self.options);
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
        let rendered = render_checked_with_cache(
            &self.doc,
            page,
            key.scale(),
            self.options,
            &cancel,
            &render_cache,
        )
        .ok()?;
        let pixels = rendered_to_pixels(&rendered);
        let partial = rendered.partial;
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
        let Ok(pt) = self.doc.page_text(page) else {
            return;
        };
        let Some(caret) = pt.hit(x, y) else {
            return;
        };
        if !extend {
            self.selection_anchor = Some((page, caret.byte));
            self.selection = None;
        } else if let Some((anchor_page, anchor_byte)) = self.selection_anchor {
            if anchor_page == page {
                let (a, b) = if anchor_byte <= caret.byte {
                    (anchor_byte, caret.byte)
                } else {
                    (caret.byte, anchor_byte)
                };
                if a < b {
                    self.selection = Some((page, a, b));
                } else {
                    self.selection = None;
                }
            }
        }
    }

    /// Select all text on `page` (for `Ctrl+A`).
    pub fn select_all(&mut self, page: usize) {
        let Ok(pt) = self.doc.page_text(page) else {
            self.selection = None;
            self.selection_anchor = None;
            return;
        };
        if !pt.text.is_empty() {
            self.selection_anchor = Some((page, 0));
            self.selection = Some((page, 0, pt.text.len()));
        } else {
            self.selection = None;
            self.selection_anchor = None;
        }
    }

    /// Return the currently selected logical UTF-8 text, if any.
    pub fn selected_text(&self) -> Option<String> {
        let (page, start, end) = self.selection?;
        let pt = self.doc.page_text(page).ok()?;
        let s = pt.slice(start..end);
        if s.is_empty() {
            None
        } else {
            Some(s.to_string())
        }
    }

    /// Map a toolbar highlight colour index (`0=Yellow, 1=Mint, 2=Sky, 3=Rose`) to saved PDF RGB.
    pub fn markup_palette_rgb(kind: AnnotationKind, color_idx: i32) -> [f32; 3] {
        match kind {
            AnnotationKind::Highlight => match color_idx {
                1 => [0.49, 0.91, 0.66], // Mint
                2 => [0.49, 0.78, 0.97], // Sky
                3 => [0.98, 0.61, 0.69], // Rose
                _ => [1.0, 0.90, 0.30],  // Yellow
            },
            AnnotationKind::Underline => [0.09, 0.46, 0.71],
            AnnotationKind::StrikeOut => [0.82, 0.22, 0.20],
            AnnotationKind::StickyNote => [0.98, 0.78, 0.20],
        }
    }

    /// Apply a text markup annotation (`Highlight`, `Underline`, or `StrikeOut`) to the current
    /// text selection. Pushes one undoable action in `EditSession`.
    pub fn markup_selection(
        &mut self,
        kind: AnnotationKind,
        color_idx: i32,
        author: &str,
    ) -> Result<String> {
        let Some((page, start, end)) = self.selection else {
            return Err(Error::InvalidPdf(
                "select text on the page first before adding markup".to_string(),
            ));
        };
        let pt = self.doc.page_text(page)?;
        let quads = pt.selection_rects(start..end);
        if quads.is_empty() {
            return Err(Error::InvalidPdf(
                "selected text has no bounding rectangles".to_string(),
            ));
        }
        let quote = pt.slice(start..end).trim().to_string();
        let color = Self::markup_palette_rgb(kind, color_idx);
        let id = self
            .edit
            .add_text_markup(page, kind, quads, color, quote, "", author)?;
        self.selection = None;
        self.selection_anchor = None;
        Ok(id)
    }

    /// Add a sticky note at rotated view-space `(vx, vy)` on `page` (or a threaded reply when
    /// `parent_id` is non-empty). Pushes one undoable action in `EditSession`.
    pub fn add_note_or_reply(
        &mut self,
        page: usize,
        vx: f32,
        vy: f32,
        contents: &str,
        parent_id: &str,
        author: &str,
    ) -> Result<String> {
        let trimmed = contents.trim();
        if trimmed.is_empty() {
            return Err(Error::InvalidPdf("note text cannot be empty".to_string()));
        }
        if !parent_id.is_empty() {
            return self.edit.reply_to_annotation(parent_id, trimmed, author);
        }
        let info = self.doc.page_info(page)?;
        let (px, py) = view_to_page(info, self.options.rotation, vx, vy);
        let color = AnnotationKind::StickyNote.default_color();
        self.edit.add_sticky_note(page, px, py, color, trimmed, author)
    }

    /// Delete an annotation or sticky note by `/NM` ID (one undoable action).
    pub fn delete_comment(&mut self, id: &str) -> Result<bool> {
        self.edit.delete_annotation(id)
    }

    /// Set the active comments-sidebar filter string.
    pub fn set_comment_filter(&mut self, filter: String) {
        self.comment_filter = filter;
    }

    /// Build the filtered comments & annotations list for the sidebar (roots followed by replies).
    pub fn comment_entries(&self) -> Vec<CommentEntry> {
        let all = self.edit.annotations();
        let filter = self.comment_filter.trim();

        let matches_filter = |ann: &wathaeq_core::AnnotationRecord| -> bool {
            if filter.is_empty() {
                return true;
            }
            !find_matches(0, &ann.contents, filter).is_empty()
                || !find_matches(0, &ann.quote, filter).is_empty()
                || !find_matches(0, &ann.author, filter).is_empty()
        };

        let mut replies_by_parent: HashMap<&str, Vec<&wathaeq_core::AnnotationRecord>> =
            HashMap::new();
        let mut roots: Vec<&wathaeq_core::AnnotationRecord> = Vec::new();
        for ann in &all {
            if let Some(ref pid) = ann.in_reply_to {
                replies_by_parent.entry(pid.as_str()).or_default().push(ann);
            } else {
                roots.push(ann);
            }
        }

        let to_entry = |ann: &wathaeq_core::AnnotationRecord, is_reply: bool| -> CommentEntry {
            let kind = match ann.kind {
                AnnotationKind::Highlight => 0,
                AnnotationKind::Underline => 1,
                AnnotationKind::StrikeOut => 2,
                AnnotationKind::StickyNote => 3,
            };
            let rgb = ann.color;
            let color = slint::Color::from_rgb_u8(
                (rgb[0].clamp(0.0, 1.0) * 255.0).round() as u8,
                (rgb[1].clamp(0.0, 1.0) * 255.0).round() as u8,
                (rgb[2].clamp(0.0, 1.0) * 255.0).round() as u8,
            );
            let view_y = self
                .doc
                .page_info(ann.page)
                .map(|info| page_rect_to_view(info, self.options.rotation, ann.rect).y)
                .unwrap_or(ann.rect.y);
            CommentEntry {
                id: ann.id.clone().into(),
                page: ann.page as i32,
                kind,
                color,
                author: ann.author.clone().into(),
                quote: ann.quote.clone().into(),
                contents: ann.contents.clone().into(),
                is_reply,
                parent_id: ann.in_reply_to.clone().unwrap_or_default().into(),
                y: view_y,
            }
        };

        let mut out = Vec::new();
        for root in roots {
            let replies = replies_by_parent.get(root.id.as_str());
            let root_ok = matches_filter(root)
                || replies.is_some_and(|rs| rs.iter().any(|r| matches_filter(r)));
            if !root_ok {
                continue;
            }
            out.push(to_entry(root, false));
            if let Some(rs) = replies {
                for r in rs {
                    out.push(to_entry(r, true));
                }
            }
        }
        out
    }

    /// Export all annotations & threaded replies as Markdown (EN or AR).
    pub fn export_comments_summary(&self, rtl: bool) -> String {
        export_comments_markdown(&self.edit.annotations(), rtl)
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
        self.step_match(query, backward, rtl)
    }

    /// Apply search results produced on a background worker and step to the requested match.
    fn apply_search_results(
        &mut self,
        query: String,
        matches: Vec<SearchMatch>,
        capped: bool,
        backward: bool,
        rtl: bool,
    ) -> (i32, f32, String) {
        self.last_query = query.clone();
        self.matches = matches;
        self.matches_capped = capped;
        self.active_match = None;
        self.step_match(&query, backward, rtl)
    }

    fn step_match(&mut self, query: &str, backward: bool, rtl: bool) -> (i32, f32, String) {
        if self.matches.is_empty() {
            let msg = if query.trim().is_empty() {
                String::new()
            } else if rtl {
                "لا توجد نتائج".to_string()
            } else {
                "No matches".to_string()
            };
            return (-1, 0.0, msg);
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
        let has_selection = self.selection.is_some_and(|(p, _, _)| p == page);
        if !has_match && !has_selection {
            return Vec::new();
        }
        let Ok(info) = self.doc.page_info(page) else {
            return Vec::new();
        };
        let Ok(pt) = self.doc.page_text(page) else {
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

        if let Some((sel_page, start, end)) = self.selection {
            if sel_page == page {
                for r in pt.selection_rects(start..end) {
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
        }

        out
    }

    /// Resolve a user click on `page` at `(vx, vy)` in *rotated view* points into an internal jump
    /// or classified external URI.
    pub fn activate(&self, page: usize, vx: f32, vy: f32) -> Option<ActivatedTarget> {
        let info = self.doc.page_info(page).ok()?;
        let (x, y) = view_to_page(info, self.options.rotation, vx, vy);
        let link = self.doc.link_at(page, x, y).ok()??;
        match &link.target {
            LinkTarget::InternalPage(target_page) => Some(ActivatedTarget::JumpPage(*target_page)),
            LinkTarget::ExternalUri(uri) => match classify_link(uri) {
                LinkClass::Allowed { .. } => Some(ActivatedTarget::ExternalUri(uri.clone())),
                LinkClass::Blocked { reason } => {
                    tracing::warn!(reason, "blocked unsafe PDF link click");
                    None
                }
            },
            LinkTarget::Blocked(kind) => {
                tracing::warn!(?kind, "blocked active PDF link action");
                None
            }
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
    /// - `2`: Alert (neutralized active content, weak cipher, or partial signature range — coral ⚠)
    pub fn security_state(&self) -> i32 {
        let r = self.doc.security_report();
        let any_partial_sig = r.signatures.iter().any(|s| !s.covers_whole_document);
        let any_unverified_sig = r.signatures.iter().any(|s| !s.verified);
        if r.has_neutralized_active_content() || r.encryption.weak_cipher || any_partial_sig {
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
        let label = if r.has_neutralized_active_content() {
            let count = r.javascript_count.max(r.blocked_actions.len());
            crate::plural::format_blocked_actions(count, rtl)
        } else if r.encryption.weak_cipher {
            if rtl {
                "تشفير قديم ضعيف".to_string()
            } else {
                "Legacy weak encryption".to_string()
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

        let summary = if rtl {
            format!(
                "إصدار PDF {}{enc_line}\nنصوص جافاسكربت محظورة: {}\nإجراءات محظورة: {}\nتوقيعات غير متحققة: {}\nالمرفقات: {}",
                self.doc.metadata().pdf_version,
                r.javascript_count,
                r.blocked_actions.len(),
                r.signatures.len(),
                r.embedded_files
            )
        } else {
            format!(
                "PDF {}{enc_line}\nJavaScript blocked: {}\nBlocked actions: {}\nUnverified signatures: {}\nEmbedded files: {}",
                self.doc.metadata().pdf_version,
                r.javascript_count,
                r.blocked_actions.len(),
                r.signatures.len(),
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
    let view_bottom = view_top + view_h.max(1.0);
    let mut visible = Vec::new();
    let mut best: Option<(usize, f32)> = None;

    for (idx, m) in metrics.iter().enumerate() {
        let row_top = m.offset * scale + (idx as f32) * gap;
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
    ("zoom-in", "Zoom in", "تكبير", "Ctrl+=", false),
    ("zoom-out", "Zoom out", "تصغير", "Ctrl+-", false),
    ("fit-width", "Fit width", "ملاءمة العرض", "Ctrl+0", false),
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
    (
        "single-page",
        "Single page / continuous scroll",
        "صفحة واحدة / تمرير متواصل",
        "",
        false,
    ),
    (
        "sidebar",
        "Show or hide the sidebar",
        "إظهار الشريط الجانبي أو إخفاؤه",
        "",
        false,
    ),
    ("thumbnails", "Page thumbnails", "مصغرات الصفحات", "", false),
    ("outline", "Outline", "الفهرس", "", false),
    ("attachments", "Attachments", "المرفقات", "", false),
    ("signatures", "Signatures", "التوقيعات", "", false),
    (
        "comments",
        "Comments & notes",
        "التعليقات والملاحظات",
        "Ctrl+Shift+M",
        false,
    ),
    (
        "highlight",
        "Highlight selected text",
        "تظليل النص المحدد",
        "Ctrl+Shift+H",
        false,
    ),
    (
        "underline",
        "Underline selected text",
        "تسطير النص المحدد",
        "Ctrl+Shift+U",
        false,
    ),
    (
        "strikethrough",
        "Strikethrough selected text",
        "وضع خط وسط النص المحدد",
        "Ctrl+Shift+X",
        false,
    ),
    (
        "sticky-note",
        "Add sticky note",
        "إضافة ملاحظة لاصقة",
        "Ctrl+Shift+N",
        false,
    ),
    ("reader", "Reader view", "عرض القراءة", "", false),
    ("organize", "Organize pages", "تنظيم الصفحات", "", false),
    (
        "security",
        "Document protection details",
        "تفاصيل حماية المستند",
        "",
        false,
    ),
    ("night-paper", "Night paper", "ورق ليلي", "", false),
    (
        "theme",
        "Switch dark / light theme",
        "تبديل المظهر الداكن / الفاتح",
        "",
        false,
    ),
    (
        "language",
        "التبديل إلى العربية",
        "Switch to English",
        "",
        false,
    ),
    ("save", "Save", "حفظ", "Ctrl+S", false),
    ("undo", "Undo", "تراجع", "Ctrl+Z", false),
    ("redo", "Redo", "إعادة", "Ctrl+Y", false),
    (
        "inspector",
        "Show or hide the inspector",
        "إظهار الخصائص أو إخفاؤها",
        "",
        true,
    ),
    (
        "save-mode",
        "Switch incremental / compact save",
        "تبديل وضع الحفظ (تراكمي / مضغوط)",
        "",
        true,
    ),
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
    ("about", "About Wathaeq", "حول وثائق", "", false),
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
/// Page-organizer commands only apply while `organize`, and Save only when `can_save`.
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
            && (can_save || name != "save")
            && maktab_kit::commands::matches(query, &[&item.ar, &item.en, &item.keys])
    }));
    out
}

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
    win.global::<Tokens>().set_document_chrome(true);
    win.global::<Tokens>().set_accent(APP.accent());
    win.set_commands(Rc::new(VecModel::from(palette_items())).into());
    win.set_installed(suite::installed_model(APP));

    let binding = Rc::new(update::bind_window_updater_with_spawner(
        &win,
        updater_setup,
        spawner,
    ));

    let weak = win.as_weak();
    let chrome_installing = Arc::clone(&binding.installing_flag);
    win.on_chrome(move |action| {
        if chrome_installing.load(Ordering::SeqCst)
            && action != "minimize"
            && action != "maximize"
        {
            return;
        }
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
    win.on_filter_commands(move |items, text, organize, can_save| {
        *last.borrow_mut() = text.clone();
        Rc::new(VecModel::from(palette_rows(
            items.iter(),
            &text,
            organize,
            can_save,
        )))
        .into()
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
            w.invoke_run_command(name.into());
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
    E: Fn(ExportedPageImage, &[PathBuf]) -> std::result::Result<String, String>
        + Send
        + Sync
        + 'static,
{
    let (win, binding) = new_window_inner(update::UpdaterSetup::Production {
        active_doc_path: None,
    })?;
    win.set_rtl(rtl);
    win.set_sidebar_open(false);

    let weak = win.as_weak();
    let installing_flag = Arc::clone(&binding.installing_flag);
    let binding = Rc::clone(&binding);
    let make_sinks = Rc::new(make_sinks);
    win.on_open_document(move |raw_path| {
        if installing_flag.load(Ordering::SeqCst) {
            return;
        }
        let Some(w) = weak.upgrade() else {
            return;
        };
        let trimmed = raw_path
            .as_str()
            .trim()
            .trim_matches('"')
            .trim_matches('\'');
        if trimmed.is_empty() {
            return;
        }
        let path = PathBuf::from(trimmed);
        let bytes = match read_bounded_local_file(&path, limits) {
            Ok(b) => b,
            Err(err) => {
                w.set_error_text(format!("{err}").into());
                return;
            }
        };
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Document.pdf")
            .to_string();
        let rtl_now = w.get_rtl();
        binding.record_protected_path(path.clone());
        let (s_sink, e_sink) = (make_sinks)(path, rtl_now);
        match Session::open_with_limits(bytes.clone(), limits, filename.clone()) {
            Ok(session) => {
                w.set_error_text("".into());
                w.set_password_error("".into());
                w.set_password_required(false);
                w.set_can_save(true);
                w.set_on_device(true);
                w.set_sidebar_open(true);
                if let Err(err) = bind_session_inner(
                    &w,
                    session,
                    rtl_now,
                    Some(Box::new(s_sink)),
                    Some(Arc::new(e_sink)),
                    Rc::clone(&binding),
                ) {
                    w.set_error_text(format!("Viewer setup error: {err}").into());
                }
            }
            Err(Error::PasswordRequired) => {
                w.set_error_text("".into());
                w.set_doc_title(filename.clone().into());
                w.set_can_save(true);
                w.set_on_device(true);
                w.set_password_error("".into());
                w.set_password_required(true);
                let weak_pw = w.as_weak();
                let locked_bytes = Rc::new(RefCell::new(Some(bytes)));
                let save_cell: Rc<RefCell<Option<SaveSink>>> =
                    Rc::new(RefCell::new(Some(Box::new(s_sink))));
                let export_cell: Rc<RefCell<Option<ExportPageSink>>> =
                    Rc::new(RefCell::new(Some(Arc::new(e_sink))));
                let pw_installing = Arc::clone(&binding.installing_flag);
                let pw_binding = Rc::clone(&binding);
                w.on_unlock_password(move |pw| {
                    if pw_installing.load(Ordering::SeqCst) {
                        return;
                    }
                    let Some(win_ref) = weak_pw.upgrade() else {
                        return;
                    };
                    let rtl_cur = win_ref.get_rtl();
                    let Some(raw) = locked_bytes.borrow().clone() else {
                        return;
                    };
                    match Session::open_with_password(raw, pw.as_str(), limits, filename.clone()) {
                        Ok(session) => {
                            *locked_bytes.borrow_mut() = None;
                            win_ref.set_password_error("".into());
                            win_ref.set_password_required(false);
                            win_ref.set_sidebar_open(true);
                            let s_box = save_cell.borrow_mut().take();
                            let e_box = export_cell.borrow_mut().take();
                            if let Err(err) = bind_session_inner(
                                &win_ref,
                                session,
                                rtl_cur,
                                s_box,
                                e_box,
                                Rc::clone(&pw_binding),
                            ) {
                                win_ref.set_error_text(format!("Viewer setup error: {err}").into());
                            }
                        }
                        Err(Error::PasswordRequired) => {
                            win_ref.set_password_error(
                                if rtl_cur {
                                    "كلمة المرور غير صحيحة. حاول مرة أخرى."
                                } else {
                                    "Incorrect password. Please try again."
                                }
                                .into(),
                            );
                        }
                        Err(err) => {
                            win_ref.set_password_error(format!("{err}").into());
                        }
                    }
                });
            }
            Err(err) => {
                w.set_error_text(format!("{err}").into());
            }
        }
    });

    Ok(win)
}

/// Build and wire a standalone `ViewerWindow` with background worker rendering and search.
pub fn window(session: Session, rtl: bool) -> std::result::Result<ViewerWindow, slint::PlatformError> {
    let (win, binding) = new_window_inner(update::UpdaterSetup::Production {
        active_doc_path: None,
    })?;
    bind_session_inner(&win, session, rtl, None, None, binding)?;
    Ok(win)
}

type SaveSink = Box<dyn Fn(Vec<u8>, bool, &[PathBuf]) -> std::result::Result<String, String>>;
type ExportPageSink =
    Arc<dyn Fn(ExportedPageImage, &[PathBuf]) -> std::result::Result<String, String> + Send + Sync>;
type RefreshReader = Rc<dyn Fn(&ViewerWindow, &mut Session)>;

/// Build and wire a standalone editable `ViewerWindow` with disk save and streaming per-page image
/// export sinks (executed on a background export worker thread so large exports never block UI).
pub fn window_editable(
    session: Session,
    rtl: bool,
    on_save: impl Fn(Vec<u8>, bool, &[PathBuf]) -> std::result::Result<String, String> + 'static,
    on_export_page: impl Fn(ExportedPageImage, &[PathBuf]) -> std::result::Result<String, String>
        + Send
        + Sync
        + 'static,
) -> std::result::Result<ViewerWindow, slint::PlatformError> {
    window_editable_for_file(session, rtl, None, on_save, on_export_page)
}

/// Build and wire a standalone editable `ViewerWindow`, recording `active_doc_path` with the
/// in-app updater so updates are blocked if the open PDF resides inside the managed install folder.
pub fn window_editable_for_file(
    session: Session,
    rtl: bool,
    active_doc_path: Option<PathBuf>,
    on_save: impl Fn(Vec<u8>, bool, &[PathBuf]) -> std::result::Result<String, String> + 'static,
    on_export_page: impl Fn(ExportedPageImage, &[PathBuf]) -> std::result::Result<String, String>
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
    on_export_page: impl Fn(ExportedPageImage, &[PathBuf]) -> std::result::Result<String, String>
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
    on_export_page: impl Fn(ExportedPageImage, &[PathBuf]) -> std::result::Result<String, String>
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
    on_export_page: impl Fn(ExportedPageImage, &[PathBuf]) -> std::result::Result<String, String>
        + Send
        + Sync
        + 'static,
) -> std::result::Result<ViewerWindow, slint::PlatformError> {
    window_locked_editable_for_file(bytes, limits, filename, rtl, None, on_save, on_export_page)
}

/// Build a password-locked editable `ViewerWindow`, recording `active_doc_path` with the
/// in-app updater so updates are blocked if the open PDF resides inside the managed install folder.
pub fn window_locked_editable_for_file(
    bytes: Vec<u8>,
    limits: Limits,
    filename: String,
    rtl: bool,
    active_doc_path: Option<PathBuf>,
    on_save: impl Fn(Vec<u8>, bool, &[PathBuf]) -> std::result::Result<String, String> + 'static,
    on_export_page: impl Fn(ExportedPageImage, &[PathBuf]) -> std::result::Result<String, String>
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
    on_export_page: impl Fn(ExportedPageImage, &[PathBuf]) -> std::result::Result<String, String>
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
        match Session::open_with_password(raw, pw.as_str(), limits, filename.clone()) {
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

struct ExportFlightGuard {
    active_exports: Arc<AtomicUsize>,
}

impl ExportFlightGuard {
    fn enter(active_exports: Arc<AtomicUsize>) -> Self {
        active_exports.fetch_add(1, Ordering::AcqRel);
        Self { active_exports }
    }
}

impl Drop for ExportFlightGuard {
    fn drop(&mut self) {
        self.active_exports.fetch_sub(1, Ordering::AcqRel);
    }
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
    let installing_flag = Arc::clone(&updater_binding.installing_flag);
    let active_exports = Arc::clone(&updater_binding.active_exports);
    win.set_rtl(rtl);

    let page_count = session.document().page_count();
    let metrics = session.page_metrics();
    let max_w = session.max_page_width();
    let (paper_w, paper_h) = metrics
        .first()
        .map(|m| (m.w, m.h))
        .unwrap_or((612.0, 792.0));

    win.set_doc_title(session.title().into());
    win.set_pages(page_count as i32);
    win.set_paper_width(paper_w);
    win.set_paper_height(paper_h);
    win.set_max_paper_width(max_w);
    win.set_sizes(Rc::new(VecModel::from(metrics)).into());

    let versions = Rc::new(VecModel::from(vec![0i32; page_count * 2]));
    let marks = Rc::new(VecModel::from(vec![0i32; page_count]));
    win.set_versions(versions.clone().into());
    win.set_marks(marks.clone().into());

    win.set_outline(Rc::new(VecModel::from(session.visible_outline())).into());

    let att_entries: Vec<AttachmentEntry> = session
        .document()
        .embedded_files()
        .iter()
        .map(|f| AttachmentEntry {
            name: f.name.clone().into(),
            detail: f
                .size_bytes
                .map(|b| format!("{b} B"))
                .unwrap_or_else(|| "—".to_string())
                .into(),
            warning: f.potentially_executable,
        })
        .collect();
    win.set_attachments(Rc::new(VecModel::from(att_entries)).into());

    let sig_entries: Vec<SignatureEntry> = session
        .document()
        .security_report()
        .signatures
        .iter()
        .map(|s| SignatureEntry {
            signer: s
                .signer_name
                .clone()
                .unwrap_or_else(|| s.field_name.clone())
                .into(),
            detail: s
                .signing_time
                .clone()
                .or_else(|| s.sub_filter.clone())
                .unwrap_or_default()
                .into(),
            whole_doc: s.covers_whole_document,
            verified: s.verified,
        })
        .collect();
    win.set_signatures(Rc::new(VecModel::from(sig_entries)).into());

    let (sec_alert, sec_label, sec_summary) = session.security_display(rtl);
    win.set_security_alert(sec_alert);
    win.set_security_state(session.security_state());
    win.set_security_label(sec_label.into());
    win.set_security_summary(sec_summary.into());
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
        session.document(),
    ))));
    let worker_queue = Arc::clone(&queue);
    let (wake_tx, wake_rx) = mpsc::channel::<()>();
    let (done_tx, done_rx) = mpsc::channel::<RenderOutcome>();
    let weak_for_worker = win.as_weak();

    if let Err(err) = std::thread::Builder::new()
        .name("wathaeq-render".to_string())
        .spawn(move || {
            'worker: loop {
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
                        let res = render_checked_with_cache(
                            &doc_arc,
                            job.page,
                            job.scale(),
                            opts,
                            &stop,
                            &render_cache,
                        );
                        if let Ok(mut guard) = worker_queue.lock() {
                            guard.finish_for_epoch(epoch, gen, job);
                        }
                        let outcome = match res {
                            Ok(rendered) => RenderOutcome::Ready {
                                epoch,
                                gen,
                                key: job,
                                pixels: rendered_to_pixels(&rendered),
                                partial: rendered.partial,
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

    let state = Rc::new(RefCell::new(session));
    let done_rx = Rc::new(RefCell::new(done_rx));

    // Background search coordination (cancels superseded queries cleanly).
    let search_gen = Rc::new(RefCell::new(0u64));
    let search_cancel: Rc<RefCell<Option<Arc<AtomicBool>>>> = Rc::new(RefCell::new(None));
    let (search_done_tx, search_done_rx) = mpsc::channel::<SearchOutcome>();
    let search_done_rx = Rc::new(RefCell::new(search_done_rx));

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
        win.on_drain_export(move || {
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
                            if !summary.partial_pages.is_empty() || !summary.clamped_pages.is_empty() {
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
                        {
                            continue;
                        }
                        let pinned = s.visible_pages.clone();
                        let inserted = if key.thumbnail {
                            s.thumb_cache.insert(key, pixels, partial, &pinned)
                        } else {
                            s.page_cache.insert(key, pixels, partial, &pinned)
                        };
                        if !inserted {
                            // Never bump versions if insertion failed; avoids infinite render loops.
                            tracing::warn!(page = key.page, thumb = key.thumbnail, "rendered bitmap exceeded cache budget");
                            continue;
                        }
                        if !key.thumbnail || partial {
                            let existing = s.partial_pages.get(&key.page).copied().unwrap_or(false);
                            s.partial_pages.insert(key.page, if key.thumbnail { existing || partial } else { partial });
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
                    w.set_error_text("".into());
                } else if render_failed {
                    let rtl_now = w.get_rtl();
                    w.set_error_text(
                        if rtl_now {
                            "تعذّر عرض إحدى الصفحات."
                        } else {
                            "Failed to render a page."
                        }
                        .into(),
                    );
                }
            }
        });
    }

    // Drain completed background searches using current UI language
    {
        let state = Rc::clone(&state);
        let search_gen = Rc::clone(&search_gen);
        let search_done_rx = Rc::clone(&search_done_rx);
        let marks = Rc::clone(&marks);
        let weak = win.as_weak();
        win.on_drain_search(move || {
            let cur_gen = *search_gen.borrow();
            let rtl_now = weak.upgrade().map(|w| w.get_rtl()).unwrap_or(false);
            while let Ok(outcome) = search_done_rx.borrow().try_recv() {
                if outcome.gen != cur_gen {
                    continue;
                }
                let (page_idx, y, status) = state.borrow_mut().apply_search_results(
                    outcome.query,
                    outcome.matches,
                    outcome.capped,
                    outcome.backward,
                    rtl_now,
                );
                for i in 0..marks.row_count() {
                    if let Some(v) = marks.row_data(i) {
                        marks.set_row_data(i, v.wrapping_add(1));
                    }
                }
                if let Some(w) = weak.upgrade() {
                    w.set_match_y(y);
                    w.set_status(status.into());
                    if page_idx >= 0 {
                        w.invoke_jump(page_idx, y);
                    }
                }
            }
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
            let key = RenderKey::new(page, bounded_scale, thumb, s.options);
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
            Image::default()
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

            let visible = if single_mode {
                let idx = (cur_page_1based.max(1) as usize - 1).min(total - 1);
                vec![idx]
            } else {
                let metrics = s.page_metrics();
                let (vis, dominant) = compute_visible_pages(&metrics, view_top, view_h, scale, gap);
                if let Some(best_page) = dominant {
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
                s.visible_pages = visible;
            }
            if let Some(w) = weak.upgrade() {
                w.set_partial_notice(s.any_visible_partial());
            }
        });
    }

    // Wire `highlights` (returns immediately with zero extraction when unused)
    {
        let state = Rc::clone(&state);
        win.on_highlights(move |page, _mark| {
            let boxes = state.borrow().highlights_for_page(page.max(0) as usize);
            Rc::new(VecModel::from(boxes)).into()
        });
    }

    // Wire `select` and `select-all` (also invalidates previous page's stale selection highlights)
    {
        let state = Rc::clone(&state);
        let marks = Rc::clone(&marks);
        win.on_select(move |page, x, y, extend| {
            let p = page.max(0) as usize;
            let prev = state.borrow().selection_page();
            state.borrow_mut().select(p, x, y, extend);
            if let Some(old_p) = prev {
                if old_p != p {
                    if let Some(v) = marks.row_data(old_p) {
                        marks.set_row_data(old_p, v.wrapping_add(1));
                    }
                }
            }
            if let Some(v) = marks.row_data(p) {
                marks.set_row_data(p, v.wrapping_add(1));
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let marks = Rc::clone(&marks);
        win.on_select_all(move |page| {
            let p = page.max(0) as usize;
            let prev = state.borrow().selection_page();
            state.borrow_mut().select_all(p);
            if let Some(old_p) = prev {
                if old_p != p {
                    if let Some(v) = marks.row_data(old_p) {
                        marks.set_row_data(old_p, v.wrapping_add(1));
                    }
                }
            }
            if let Some(v) = marks.row_data(p) {
                marks.set_row_data(p, v.wrapping_add(1));
            }
        });
    }

    // Wire `copy` (single long-lived clipboard behind `desktop-clipboard` + `copy-text` callback)
    {
        let state = Rc::clone(&state);
        let weak = win.as_weak();
        #[cfg(feature = "desktop-clipboard")]
        let clipboard: Rc<RefCell<Option<arboard::Clipboard>>> = Rc::new(RefCell::new(None));
        win.on_copy(move || {
            if let Some(text) = state.borrow().selected_text() {
                if let Some(w) = weak.upgrade() {
                    w.invoke_copy_text(text.clone().into());
                }
                #[cfg(feature = "desktop-clipboard")]
                {
                    let mut guard = clipboard.borrow_mut();
                    if guard.is_none() {
                        *guard = arboard::Clipboard::new().ok();
                    }
                    if let Some(cb) = guard.as_mut() {
                        let _ = cb.set_text(text);
                    }
                }
            }
        });
    }

    // Wire `find`: ALWAYS invalidate outstanding background search before ANY query transition!
    {
        let state = Rc::clone(&state);
        let marks = Rc::clone(&marks);
        let search_gen = Rc::clone(&search_gen);
        let search_cancel = Rc::clone(&search_cancel);
        let search_done_tx = search_done_tx.clone();
        let weak = win.as_weak();
        win.on_find(move |query, back| {
            // Always cancel in-flight worker and advance generation so stale results can never resurrect.
            if let Some(prev) = search_cancel.borrow_mut().take() {
                prev.store(true, Ordering::Relaxed);
            }
            let gen = {
                let mut g = search_gen.borrow_mut();
                *g = g.wrapping_add(1);
                *g
            };

            let rtl_now = weak.upgrade().map(|w| w.get_rtl()).unwrap_or(false);
            let q_str = query.to_string();
            let same_query = state.borrow().last_query == q_str;
            if same_query || q_str.trim().is_empty() {
                let (page_idx, y, status) = state.borrow_mut().find(&q_str, back, rtl_now);
                if let Some(w) = weak.upgrade() {
                    w.set_match_y(y);
                    w.set_status(status.into());
                }
                for i in 0..marks.row_count() {
                    if let Some(v) = marks.row_data(i) {
                        marks.set_row_data(i, v.wrapping_add(1));
                    }
                }
                return page_idx;
            }

            let cancel = Arc::new(AtomicBool::new(false));
            *search_cancel.borrow_mut() = Some(Arc::clone(&cancel));

            let (doc, page_order) = {
                let s = state.borrow();
                let total = s.doc.page_count();
                let mut seen = vec![false; total];
                let mut order = Vec::with_capacity(total);
                for &vp in &s.visible_pages {
                    if vp < total && !seen[vp] {
                        seen[vp] = true;
                        order.push(vp);
                    }
                }
                for (p, was_seen) in seen.iter().enumerate() {
                    if !*was_seen {
                        order.push(p);
                    }
                }
                (Arc::clone(&s.doc), order)
            };

            if let Some(w) = weak.upgrade() {
                w.set_status(if rtl_now { "جارٍ البحث…" } else { "Searching…" }.into());
            }

            let tx = search_done_tx.clone();
            let weak_cb = weak.clone();
            if std::thread::Builder::new()
                .name("wathaeq-search".to_string())
                .spawn(move || {
                    if let Ok((matches, capped)) =
                        doc.search_cancellable_with_cap(&q_str, &page_order, &cancel)
                    {
                        let _ = tx.send(SearchOutcome {
                            gen,
                            query: q_str,
                            matches,
                            capped,
                            backward: back,
                        });
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = weak_cb.upgrade() {
                                w.invoke_drain_search();
                            }
                        });
                    }
                })
                .is_err()
            {
                let (page_idx, y, status) = state.borrow_mut().find(query.as_str(), back, rtl_now);
                if let Some(w) = weak.upgrade() {
                    w.set_match_y(y);
                    w.set_status(status.into());
                }
                return page_idx;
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
                        w.invoke_jump(dest as i32, 0.0);
                    }
                    ActivatedTarget::ExternalUri(uri) => {
                        if let LinkClass::Allowed {
                            host,
                            punycode_host,
                            has_userinfo,
                            is_ip_literal,
                            ..
                        } = classify_link(&uri)
                        {
                            w.set_pending_link_host(host.into());
                            w.set_pending_link_warning(punycode_host || has_userinfo || is_ip_literal);
                            w.set_pending_link_url(uri.into());
                        }
                    }
                }
            }
        });
    }
    {
        let weak = win.as_weak();
        win.on_confirm_link(move |uri| {
            if let Some(w) = weak.upgrade() {
                w.invoke_link(uri);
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
            let (sec_alert, sec_label, sec_summary) = s.security_display(rtl_now);
            let sec_state = s.security_state();
            let trunc = s.truncation_notice(rtl_now);
            let footer = s.footer_meta(rtl_now);
            let status = s.format_search_status(rtl_now);
            if let Some(w) = weak.upgrade() {
                w.set_security_alert(sec_alert);
                w.set_security_state(sec_state);
                w.set_security_label(sec_label.into());
                w.set_security_summary(sec_summary.into());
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
            if let Ok(mut q) = queue.lock() {
                q.reqs.clear_all();
            }
            let mut s = state.borrow_mut();
            s.set_rotation(rot.max(0) as u16);
            let metrics = s.page_metrics();
            let max_w = s.max_page_width();
            if let Some(w) = weak.upgrade() {
                if let Some(first) = metrics.first() {
                    w.set_paper_width(first.w);
                    w.set_paper_height(first.h);
                }
                w.set_max_paper_width(max_w);
                w.set_sizes(Rc::new(VecModel::from(metrics)).into());
                w.set_partial_notice(false);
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
            state.borrow_mut().set_invert_paper(invert);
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
                    if let Some(prev) = search_cancel.borrow_mut().take() {
                        prev.store(true, Ordering::Relaxed);
                    }
                    {
                        let mut g = search_gen.borrow_mut();
                        *g = g.wrapping_add(1);
                    }
                    // Atomically bump epoch, replace Document snapshot, and clear/cancel render queue!
                    let ver_base = if let Ok(mut q) = queue.lock() {
                        let ep = q.advance_doc(Arc::clone(s.document()));
                        (ep as i32).wrapping_mul(1024)
                    } else {
                        1
                    };
                    let new_count = s.document().page_count();
                    let metrics = s.page_metrics();
                    let max_w = s.max_page_width();
                    let (paper_w, paper_h) = metrics
                        .first()
                        .map(|m| (m.w, m.h))
                        .unwrap_or((612.0, 792.0));
                    let rtl_now = w.get_rtl();
                    versions.set_vec(vec![ver_base; new_count * 2]);
                    marks.set_vec(vec![ver_base; new_count]);
                    w.set_pages(new_count as i32);
                    w.set_paper_width(paper_w);
                    w.set_paper_height(paper_h);
                    w.set_max_paper_width(max_w);
                    w.set_sizes(Rc::new(VecModel::from(metrics)).into());
                    w.set_outline(Rc::new(VecModel::from(s.visible_outline())).into());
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
        let updater_binding = Rc::clone(&updater_binding);
        win.on_organize_insert_from_file(move |path_str, range_str, at_idx| {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            let trimmed = path_str.as_str().trim();
            if trimmed.is_empty() {
                return;
            }
            let mut s = state.borrow_mut();
            let limits = s.edit.limits();
            let res = read_bounded_local_file(std::path::Path::new(trimmed), limits).and_then(
                |bytes| {
                    let insert_at = (at_idx.max(0) as usize).min(s.edit.page_count());
                    if bytes.starts_with(b"%PDF-") {
                        let range_t = range_str.as_str().trim();
                        if range_t.is_empty() {
                            s.organize_insert_pdf_bytes(bytes, "", None, insert_at)
                        } else {
                            let tmp = Document::open(bytes.clone(), limits)?;
                            let parsed = parse_page_list_ordered(range_t, tmp.page_count())?;
                            s.organize_insert_pdf_bytes(bytes, "", Some(&parsed), insert_at)
                        }
                    } else {
                        s.organize_insert_image_bytes(&bytes, insert_at).map(|()| 1)
                    }
                },
            );
            if let Some(w) = weak.upgrade() {
                match res {
                    Ok(n) => {
                        let p = PathBuf::from(trimmed);
                        s.record_contributing_path(p.clone());
                        updater_binding.record_protected_path(p);
                        w.invoke_mark_insert_inline_applied(path_str.clone(), range_str.clone());
                        w.set_error_text("".into());
                        refresh(&w, &mut s);
                        let rtl_now = w.get_rtl();
                        w.set_status(crate::plural::format_inserted_pages(n, rtl_now).into());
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
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_organize_merge_add(move |path_str, range_str| {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            let trimmed = path_str.as_str().trim();
            if trimmed.is_empty() {
                return;
            }
            let mut s = state.borrow_mut();
            let path = std::path::Path::new(trimmed);
            let label = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Document".to_string());
            let limits = s.edit.limits();
            let range_t = range_str.as_str().trim();
            let res: Result<()> = read_bounded_local_file(path, limits).and_then(|bytes| {
                let parsed_pages = if range_t.is_empty() {
                    None
                } else if bytes.starts_with(b"%PDF-") {
                    let tmp = Document::open(bytes.clone(), limits)?;
                    Some(parse_page_list_ordered(range_t, tmp.page_count())?)
                } else {
                    return Err(Error::InvalidPdf(
                        "page range selection is only supported for PDF files".to_string(),
                    ));
                };
                s.merge_queue_add(MergeQueueItem {
                    label,
                    bytes: Arc::from(bytes),
                    password: String::new(),
                    pages: parsed_pages,
                    source_path: Some(PathBuf::from(trimmed)),
                })
            });
            if let Some(w) = weak.upgrade() {
                match res {
                    Ok(()) => {
                        w.invoke_mark_insert_inline_applied(path_str.clone(), range_str.clone());
                        w.set_error_text("".into());
                        sync_organizer_ui(&w, &s);
                    }
                    Err(err) => w.set_error_text(format!("{err}").into()),
                }
            }
        });
    }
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
        let updater_binding = Rc::clone(&updater_binding);
        win.on_organize_merge_apply(move || {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            let mut s = state.borrow_mut();
            let at = s.edit.page_count();
            let res = s.merge_queue_apply(at);
            if let Some(w) = weak.upgrade() {
                match res {
                    Ok(n) => {
                        for p in s.contributing_paths() {
                            updater_binding.record_protected_path(p.clone());
                        }
                        w.set_error_text("".into());
                        refresh(&w, &mut s);
                        let rtl_now = w.get_rtl();
                        w.set_status(crate::plural::format_merged_pages(n, rtl_now).into());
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
        win.on_organize_crop_margins(move |margin_pt| {
            if installing.load(Ordering::SeqCst) {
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
            let mut s = state.borrow_mut();
            if s.organize_redo() {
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
        win.on_organize_apply_watermark(move |text, opacity, angle, behind, tile| {
            if installing.load(Ordering::SeqCst) {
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
    // Wire Issue #16 Annotation, markup, sticky note & comments callbacks
    {
        let state = Rc::clone(&state);
        let refresh = Rc::clone(&refresh_reader);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_add_markup(move |kind_id, color_idx| {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            let kind = match kind_id {
                1 => AnnotationKind::Underline,
                2 => AnnotationKind::StrikeOut,
                _ => AnnotationKind::Highlight,
            };
            let mut s = state.borrow_mut();
            let res = s.markup_selection(kind, color_idx, "");
            if let Some(w) = weak.upgrade() {
                let rtl_now = w.get_rtl();
                match res {
                    Ok(_) => {
                        w.set_error_text("".into());
                        refresh(&w, &mut s);
                        w.set_status(
                            if rtl_now {
                                match kind {
                                    AnnotationKind::Highlight => "تمت إضافة التظليل",
                                    AnnotationKind::Underline => "تمت إضافة التسطير",
                                    AnnotationKind::StrikeOut => "تمت إضافة خط وسط النص",
                                    AnnotationKind::StickyNote => "تمت إضافة الملاحظة",
                                }
                            } else {
                                match kind {
                                    AnnotationKind::Highlight => "Highlight added",
                                    AnnotationKind::Underline => "Underline added",
                                    AnnotationKind::StrikeOut => "Strikethrough added",
                                    AnnotationKind::StickyNote => "Note added",
                                }
                            }
                            .into(),
                        );
                    }
                    Err(_) => {
                        w.set_status(
                            if rtl_now {
                                "حدّد نصاً في الصفحة أولاً"
                            } else {
                                "Select text on the page first"
                            }
                            .into(),
                        );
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
        win.on_add_note(move |page, vx, vy, contents, parent_id| {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            let mut s = state.borrow_mut();
            let res = s.add_note_or_reply(
                page.max(0) as usize,
                vx,
                vy,
                contents.as_str(),
                parent_id.as_str(),
                "",
            );
            if let Some(w) = weak.upgrade() {
                let rtl_now = w.get_rtl();
                match res {
                    Ok(_) => {
                        w.set_error_text("".into());
                        refresh(&w, &mut s);
                        w.set_status(
                            if rtl_now {
                                if parent_id.is_empty() {
                                    "تمت إضافة الملاحظة"
                                } else {
                                    "تمت إضافة الرد"
                                }
                            } else if parent_id.is_empty() {
                                "Sticky note added"
                            } else {
                                "Reply added"
                            }
                            .into(),
                        );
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
        win.on_delete_comment(move |id| {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            let mut s = state.borrow_mut();
            let res = s.delete_comment(id.as_str());
            if let Some(w) = weak.upgrade() {
                let rtl_now = w.get_rtl();
                match res {
                    Ok(true) => {
                        w.set_error_text("".into());
                        refresh(&w, &mut s);
                        w.set_status(
                            if rtl_now {
                                "تم حذف التعليق"
                            } else {
                                "Comment deleted"
                            }
                            .into(),
                        );
                    }
                    Ok(false) => {}
                    Err(err) => w.set_error_text(format!("{err}").into()),
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let weak = win.as_weak();
        win.on_filter_comments(move |query| {
            let mut s = state.borrow_mut();
            s.set_comment_filter(query.to_string());
            if let Some(w) = weak.upgrade() {
                w.set_comments(Rc::new(VecModel::from(s.comment_entries())).into());
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let weak = win.as_weak();
        win.on_export_comments(move || {
            let rtl_now = weak.upgrade().map(|w| w.get_rtl()).unwrap_or(false);
            let md = state.borrow().export_comments_summary(rtl_now);
            if let Some(w) = weak.upgrade() {
                w.invoke_comments_exported(md.into());
                w.set_status(
                    if rtl_now {
                        "تم تجهيز ملخص التعليقات"
                    } else {
                        "Comments summary exported"
                    }
                    .into(),
                );
            }
        });
    }

    {
        let state = Rc::clone(&state);
        let weak = win.as_weak();
        let installing = Arc::clone(&installing_flag);
        win.on_organize_save(move |compact, allow_decrypt| {
            if installing.load(Ordering::SeqCst) {
                return;
            }
            let mut s = state.borrow_mut();
            // Digitally signed files are saved incrementally by default so existing signatures
            // are never silently broken by a full compact rewrite.
            let effective_compact = compact && !s.edit.has_digital_signatures();
            let mode = if effective_compact {
                SaveMode::Compact
            } else {
                SaveMode::Incremental
            };
            let save_opts = SaveOptions {
                mode,
                allow_decrypt,
            };
            let impact = s.edit.inspect_save_impact(save_opts);
            let rtl_now = weak.upgrade().map(|w| w.get_rtl()).unwrap_or(false);
            if let Some(sink) = &save_sink {
                match s.save_edited_bytes_with_options(save_opts) {
                    Ok(bytes) => {
                        if let Err(verr) = s.edit.verify_saved_bytes(&bytes, save_opts) {
                            if let Some(w) = weak.upgrade() {
                                w.set_error_text(format!("{verr}").into());
                            }
                        } else {
                            match sink(bytes, effective_compact, s.contributing_paths()) {
                                Ok(msg) => {
                                    // Clear dirty ONLY after verified durable persistence succeeds!
                                    s.mark_saved();
                                    let final_msg = if impact.is_lossless() {
                                        msg
                                    } else {
                                        format!("{} — {}", msg, impact.plain_summary(rtl_now))
                                    };
                                    if let Some(w) = weak.upgrade() {
                                        sync_organizer_ui(&w, &s);
                                        w.set_error_text("".into());
                                        w.set_status(final_msg.into());
                                    }
                                }
                                Err(err) => {
                                    if let Some(w) = weak.upgrade() {
                                        w.set_error_text(err.into());
                                    }
                                }
                            }
                        }
                    }
                    Err(err) => {
                        if let Some(w) = weak.upgrade() {
                            w.set_error_text(format!("{err}").into());
                        }
                    }
                }
            }
            drop(s);
            if let Some(w) = weak.upgrade() {
                w.invoke_save_requested(compact);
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
                let extra_paths: Arc<[PathBuf]> = Arc::from(s.contributing_paths());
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

                let flight_guard = ExportFlightGuard::enter(Arc::clone(&active_exports));

                let sink = Arc::clone(sink);
                let write_lock = Arc::clone(&export_write_lock);
                let tx = export_done_tx.clone();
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
                        let _guard_flight = flight_guard;
                        let mut saved_paths: Vec<String> = Vec::new();
                        let res = export_pages_to_images_with(
                            &doc_arc,
                            pages.as_deref(),
                            opts,
                            &cancel,
                            |img| {
                                let _guard = write_lock.lock().map_err(|_| {
                                    Error::InvalidPdf("export writer lock poisoned".to_string())
                                })?;
                                if cancel.load(Ordering::Relaxed) {
                                    return Err(Error::Cancelled);
                                }
                                let dest = sink(img, &extra_paths).map_err(Error::InvalidPdf)?;
                                if !dest.is_empty() {
                                    saved_paths.push(dest);
                                }
                                Ok(())
                            },
                        )
                        .map(|summary| (summary, saved_paths))
                        .map_err(|e| format!("{e}"));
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
                        w.set_error_text(format!("Could not start background export: {err}").into());
                    }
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
    use std::io::Read;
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
    file.take(max_read)
        .read_to_end(&mut buf)
        .map_err(|e| Error::InvalidPdf(format!("failed to read source file: {e}")))?;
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
    win.set_doc_signed(session.edit.has_digital_signatures());
    win.set_comments(Rc::new(VecModel::from(session.comment_entries())).into());
    win.set_can_undo(session.edit.can_undo());
    win.set_can_redo(session.edit.can_redo());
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
        assert!(!reqs.request(k0), "active non-cancelled in-flight job coalesces");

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
        assert!(k.scale() <= 0.1874, "scale must quantize downward: {}", k.scale());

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
        assert!(cache.get(k0).is_some(), "pinned visible page 0 must stay resident");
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
        assert!(stop_b.load(Ordering::Relaxed), "returning to cached A must cancel stale in-flight B");
        assert!(reqs.is_desired(k_a), "desired key must update to A on cache hit");
        assert!(!reqs.is_desired(k_b), "stale B must fail desired check if it finishes");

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
        assert!(cache.get(p1_cur).is_some(), "current scale of visible page must remain");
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
            Arc::new(Document::open(b.finish_compact(Limits::standalone()).unwrap(), Limits::standalone()).unwrap())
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
