// SPDX-License-Identifier: MPL-2.0
//! Embeddable Slint 1.19.1 component and background-rendered `Session` for Wathaeq.
//!
//! No desktop `winit` dependency is forced here, so both **Bareed Desktop** and
//! **Bareed Mobile** can embed `WathaeqViewer` cleanly.

#![forbid(unsafe_code)]

use slint::{ComponentHandle, Image, Model, Rgba8Pixel, SharedPixelBuffer, VecModel};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use wathaeq_core::{classify_link, Document, Limits, LinkClass, LinkTarget, Result, SearchMatch};
use wathaeq_render::{render_checked, RenderOptions, Rendered};

pub use wathaeq_render::{PARTIAL_NOTICE, PARTIAL_NOTICE_AR};

slint::slint! {
    #[edition = "1.19"]
    import { AboutSlint, Button } from "std-widgets.slint";
    import {
        AttachmentEntry,
        HighlightBox,
        OutlineEntry,
        PageMetrics,
        SignatureEntry,
        WathaeqViewer,
    } from "ui/viewer.slint";

    export component ViewerWindow inherits Window {
        title: "وثائق  ·  Wathaeq";
        preferred-width: 1120px;
        preferred-height: 820px;

        in property <string> doc-title <=> view.doc-title;
        in property <int> pages <=> view.pages;
        in property <float> paper-width <=> view.paper-width;
        in property <float> paper-height <=> view.paper-height;
        in property <[PageMetrics]> sizes <=> view.sizes;
        in property <[int]> versions <=> view.versions;
        in property <[int]> marks <=> view.marks;
        in property <[OutlineEntry]> outline <=> view.outline;
        in property <[AttachmentEntry]> attachments <=> view.attachments;
        in property <[SignatureEntry]> signatures <=> view.signatures;
        in-out property <bool> dark <=> view.dark;
        in-out property <bool> invert-paper <=> view.invert-paper;
        in-out property <bool> rtl <=> view.rtl;
        in-out property <float> zoom <=> view.zoom;
        in-out property <int> rotation <=> view.rotation;
        in-out property <int> current-page <=> view.current-page;
        in-out property <bool> sidebar-open <=> view.sidebar-open;
        in property <string> status <=> view.status;
        in property <string> footer-meta <=> view.footer-meta;
        in property <string> error-text <=> view.error-text;
        in property <float> match-y <=> view.match-y;
        in property <bool> partial-notice <=> view.partial-notice;
        in property <bool> security-alert <=> view.security-alert;
        in property <string> security-label <=> view.security-label;
        in property <string> security-summary <=> view.security-summary;
        out property <string> partial-text: view.partial-text;

        public pure function incomplete-text(page: int) -> string {
            return view.incomplete-text(page);
        }

        public function jump(page: int, y: float) {
            view.jump(page, y);
        }

        callback drain();
        pure callback raster <=> view.raster;
        pure callback partial <=> view.partial;
        pure callback highlights <=> view.highlights;
        callback scrolled <=> view.scrolled;
        callback select <=> view.select;
        callback copy <=> view.copy;
        callback find <=> view.find;
        callback activate <=> view.activate;
        callback rotate-changed <=> view.rotate-changed;
        callback invert-changed <=> view.invert-changed;
        callback link(string);

        forward-focus: view;

        view := WathaeqViewer {
            width: 100%;
            height: 100%;
            about => { about-popup.show(); }
        }

        about-popup := PopupWindow {
            width: 360px;
            height: 220px;
            x: (root.width - self.width) / 2;
            y: (root.height - self.height) / 2;
            Rectangle {
                background: white;
                border-radius: 8px;
                border-width: 1px;
                border-color: #dedbd6;
                VerticalLayout {
                    padding: 14px;
                    spacing: 8px;
                    Text {
                        text: "وثائق · Wathaeq";
                        font-weight: 700;
                        horizontal-alignment: center;
                        color: #191d1b;
                    }
                    AboutSlint {}
                    Button {
                        text: root.rtl ? "إغلاق" : "Close";
                        clicked => { about-popup.close(); }
                    }
                }
            }
        }
    }
}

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
    fn new(page: usize, scale: f32, thumbnail: bool, options: RenderOptions) -> Self {
        Self {
            page,
            scale_q: (scale.clamp(0.1, 8.0) * 64.0).round() as u32,
            thumbnail,
            rotation: options.rotation % 360,
            invert_paper: options.invert_paper,
        }
    }

    fn scale(&self) -> f32 {
        (self.scale_q as f32 / 64.0).max(0.1)
    }
}

struct CachedPage {
    key: RenderKey,
    pixels: Pixels,
    partial: bool,
    bytes: usize,
}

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

    fn insert(&mut self, key: RenderKey, pixels: Pixels, partial: bool) {
        if let Some(pos) = self.entries.iter().position(|e| e.key == key) {
            if let Some(old) = self.entries.remove(pos) {
                self.used = self.used.saturating_sub(old.bytes);
            }
        }
        let bytes = (pixels.width() as usize)
            .saturating_mul(pixels.height() as usize)
            .saturating_mul(4);
        while self.entries.len() >= 1 && self.used + bytes > self.budget {
            if let Some(oldest) = self.entries.pop_front() {
                self.used = self.used.saturating_sub(oldest.bytes);
            }
        }
        self.used = self.used.saturating_add(bytes);
        self.entries.push_back(CachedPage {
            key,
            pixels,
            partial,
            bytes,
        });
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.used = 0;
    }
}

/// LIFO coalescing render queue with cooperative cancellation of superseded jobs.
#[derive(Default)]
struct Requests {
    desired: HashMap<(usize, bool), RenderKey>,
    queue: VecDeque<RenderKey>,
    running: Option<(RenderKey, Arc<AtomicBool>)>,
}

impl Requests {
    fn request(&mut self, key: RenderKey) -> bool {
        let slot = (key.page, key.thumbnail);
        if self.desired.insert(slot, key) == Some(key) {
            return false;
        }
        self.abandon(slot);
        self.queue.retain(|j| (j.page, j.thumbnail) != slot);
        self.queue.push_back(key);
        true
    }

    fn start(&mut self) -> Option<(RenderKey, Arc<AtomicBool>)> {
        let job = self.queue.pop_back()?;
        let stop = Arc::new(AtomicBool::new(false));
        self.running = Some((job, stop.clone()));
        Some((job, stop))
    }

    fn abandon(&mut self, slot: (usize, bool)) {
        if let Some((job, stop)) = &self.running {
            if (job.page, job.thumbnail) == slot {
                stop.store(true, Ordering::Relaxed);
            }
        }
    }

    fn clear_all(&mut self) {
        self.desired.clear();
        self.queue.clear();
        if let Some((_, stop)) = &self.running {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

/// Interactive state bridging a `Document` with `WathaeqViewer`.
pub struct Session {
    doc: Arc<Document>,
    title: String,
    options: RenderOptions,
    page_cache: LruCache,
    thumb_cache: LruCache,
    selection: Option<(usize, usize, usize)>,
    selection_anchor: Option<(usize, usize)>,
    matches: Vec<SearchMatch>,
    active_match: Option<usize>,
    last_query: String,
    visible_pages: Vec<usize>,
    partial_pages: HashMap<usize, bool>,
}

impl Session {
    /// Open a PDF document from raw bytes under `Limits::attachment()`.
    pub fn open(bytes: Vec<u8>) -> Result<Self> {
        Self::open_with_limits(bytes, Limits::attachment(), String::new())
    }

    /// Open a PDF document with explicit `limits` and display filename/title.
    pub fn open_with_limits(bytes: Vec<u8>, limits: Limits, filename: String) -> Result<Self> {
        let doc = Arc::new(Document::open(bytes, limits)?);
        let title = doc
            .metadata()
            .title
            .clone()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(filename);
        Ok(Self {
            doc,
            title,
            options: RenderOptions::default(),
            page_cache: LruCache::new(PAGE_CACHE_BYTES),
            thumb_cache: LruCache::new(THUMB_CACHE_BYTES),
            selection: None,
            selection_anchor: None,
            matches: Vec::new(),
            active_match: None,
            last_query: String::new(),
            visible_pages: vec![0],
            partial_pages: HashMap::new(),
        })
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

    /// Update view-only rotation (`0`, `90`, `180`, `270`), clearing cached bitmaps.
    pub fn set_rotation(&mut self, rotation: u16) {
        let norm = rotation % 360;
        if self.options.rotation != norm {
            self.options.rotation = norm;
            self.page_cache.clear();
            self.thumb_cache.clear();
        }
    }

    /// Toggle night-reading paper inversion, clearing cached bitmaps.
    pub fn set_invert_paper(&mut self, invert: bool) {
        if self.options.invert_paper != invert {
            self.options.invert_paper = invert;
            self.page_cache.clear();
            self.thumb_cache.clear();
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

    /// Synchronous raster adapter for headless tests and custom hosts.
    pub fn raster_sync(&mut self, page: usize, scale: f32, thumbnail: bool) -> Option<Image> {
        let key = RenderKey::new(page, scale, thumbnail, self.options);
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
        let rendered = render_checked(&self.doc, page, key.scale(), self.options, &cancel).ok()?;
        let pixels = rendered_to_pixels(&rendered);
        let partial = rendered.partial;
        cache.insert(key, pixels.clone(), partial);
        if !thumbnail {
            self.partial_pages.insert(page, partial);
        }
        Some(Image::from_rgba8(pixels))
    }

    /// True if any currently visible page rendered partially.
    pub fn any_visible_partial(&self) -> bool {
        self.visible_pages
            .iter()
            .any(|p| self.partial_pages.get(p).copied().unwrap_or(false))
    }

    /// Update pointer selection on `page` at `(x, y)` in rendered page points.
    pub fn select(&mut self, page: usize, x: f32, y: f32, extend: bool) {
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

    /// Run or step through Arabic-aware search matches, returning `(page_index, y_offset, status)`.
    pub fn find(&mut self, query: &str, backward: bool, rtl: bool) -> (i32, f32, String) {
        if query != self.last_query {
            self.last_query = query.to_string();
            self.matches = self.doc.search(query);
            self.active_match = None;
        }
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
            .page_text(m.page)
            .ok()
            .and_then(|pt| pt.selection_rects(m.start..m.end).first().map(|r| r.y))
            .unwrap_or(0.0);
        let status = if rtl {
            format!("النتيجة {} من {}", next + 1, len)
        } else {
            format!("Match {} of {}", next + 1, len)
        };
        (m.page as i32, y, status)
    }

    /// Return all highlight rectangles (search matches + text selection) for `page`.
    pub fn highlights_for_page(&self, page: usize) -> Vec<HighlightBox> {
        let Ok(pt) = self.doc.page_text(page) else {
            return Vec::new();
        };
        let mut out = Vec::new();

        for (idx, m) in self.matches.iter().enumerate() {
            if m.page == page {
                let active = self.active_match == Some(idx);
                for r in pt.selection_rects(m.start..m.end) {
                    out.push(HighlightBox {
                        x: r.x,
                        y: r.y,
                        w: r.w,
                        h: r.h,
                        active,
                    });
                }
            }
        }

        if let Some((sel_page, start, end)) = self.selection {
            if sel_page == page {
                for r in pt.selection_rects(start..end) {
                    out.push(HighlightBox {
                        x: r.x,
                        y: r.y,
                        w: r.w,
                        h: r.h,
                        active: false,
                    });
                }
            }
        }

        out
    }

    /// Resolve a user click on `page` at `(x, y)` into an internal jump or safe external URI.
    pub fn activate(&self, page: usize, x: f32, y: f32) -> Option<ActivatedTarget> {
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

    /// Build localized security badge label and detailed summary from `Document::security_report`.
    pub fn security_display(&self, rtl: bool) -> (bool, String, String) {
        let r = self.doc.security_report();
        let alert = r.has_neutralized_active_content();
        let label = if alert {
            if rtl {
                format!("تم حظر {} إجراء نشط", r.javascript_count.max(r.blocked_actions.len()))
            } else {
                format!("{} active item(s) blocked", r.javascript_count.max(r.blocked_actions.len()))
            }
        } else if !r.signatures.is_empty() {
            if rtl {
                format!("موقّع ({})", r.signatures.len())
            } else {
                format!("Signed ({})", r.signatures.len())
            }
        } else if rtl {
            "محمي · بدون نصوص برمجية".to_string()
        } else {
            "Protected · No scripts".to_string()
        };

        let summary = if rtl {
            format!(
                "إصدار PDF {}\nنصوص جافاسكربت محظورة: {}\nإجراءات محظورة: {}\nالتوقيعات: {}\nالمرفقات: {}",
                self.doc.metadata().pdf_version,
                r.javascript_count,
                r.blocked_actions.len(),
                r.signatures.len(),
                r.embedded_files
            )
        } else {
            format!(
                "PDF {}\nJavaScript blocked: {}\nBlocked actions: {}\nSignatures: {}\nEmbedded files: {}",
                self.doc.metadata().pdf_version,
                r.javascript_count,
                r.blocked_actions.len(),
                r.signatures.len(),
                r.embedded_files
            )
        };

        (alert, label, summary)
    }
}

/// Action returned when clicking an interactive element in the viewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivatedTarget {
    /// Jump to zero-based internal page.
    JumpPage(usize),
    /// Emit classified external URI to the host (`Bareed` or standalone app).
    ExternalUri(String),
}

fn rendered_to_pixels(r: &Rendered) -> Pixels {
    SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&r.rgba, r.width, r.height)
}

/// Build and wire a standalone `ViewerWindow` with background worker rendering.
pub fn window(session: Session, rtl: bool) -> std::result::Result<ViewerWindow, slint::PlatformError> {
    let win = ViewerWindow::new()?;
    win.set_rtl(rtl);

    let page_count = session.document().page_count();
    let metrics = session.page_metrics();
    let (paper_w, paper_h) = metrics
        .first()
        .map(|m| (m.w, m.h))
        .unwrap_or((612.0, 792.0));

    win.set_doc_title(session.title().into());
    win.set_pages(page_count as i32);
    win.set_paper_width(paper_w);
    win.set_paper_height(paper_h);
    win.set_sizes(Rc::new(VecModel::from(metrics)).into());

    let versions = Rc::new(VecModel::from(vec![0i32; page_count * 2]));
    let marks = Rc::new(VecModel::from(vec![0i32; page_count]));
    win.set_versions(versions.clone().into());
    win.set_marks(marks.clone().into());

    let outline_entries: Vec<OutlineEntry> = session
        .document()
        .outline()
        .iter()
        .map(|o| OutlineEntry {
            title: o.title.clone().into(),
            page: o.page.map(|p| p as i32).unwrap_or(-1),
            depth: o.depth as i32,
        })
        .collect();
    win.set_outline(Rc::new(VecModel::from(outline_entries)).into());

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
        })
        .collect();
    win.set_signatures(Rc::new(VecModel::from(sig_entries)).into());

    let (sec_alert, sec_label, sec_summary) = session.security_display(rtl);
    win.set_security_alert(sec_alert);
    win.set_security_label(sec_label.into());
    win.set_security_summary(sec_summary.into());
    win.set_footer_meta(
        format!(
            "PDF {} · {} {}",
            session.document().metadata().pdf_version,
            page_count,
            if rtl { "صفحة" } else { "pages" }
        )
        .into(),
    );

    // Background render worker with coalescing LIFO queue.
    let doc_arc = Arc::clone(session.document());
    let reqs = Arc::new(Mutex::new(Requests::default()));
    let (wake_tx, wake_rx) = mpsc::channel::<()>();
    let (done_tx, done_rx) = mpsc::channel::<(RenderKey, Pixels, bool)>();
    let worker_reqs = Arc::clone(&reqs);
    let weak_for_worker = win.as_weak();

    std::thread::Builder::new()
        .name("wathaeq-render".to_string())
        .spawn(move || {
            while wake_rx.recv().is_ok() {
                loop {
                    let next = {
                        let Ok(mut guard) = worker_reqs.lock() else {
                            return;
                        };
                        guard.start()
                    };
                    let Some((job, stop)) = next else {
                        break;
                    };
                    let opts = RenderOptions {
                        rotation: job.rotation,
                        invert_paper: job.invert_paper,
                    };
                    if let Ok(rendered) = render_checked(&doc_arc, job.page, job.scale(), opts, &stop) {
                        let pixels = rendered_to_pixels(&rendered);
                        let _ = done_tx.send((job, pixels, rendered.partial));
                        let weak_clone = weak_for_worker.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = weak_clone.upgrade() {
                                w.invoke_drain();
                            }
                        });
                    }
                }
            }
        })
        .ok();

    let state = Rc::new(RefCell::new(session));
    let done_rx = Rc::new(RefCell::new(done_rx));

    // Drain completed renders whenever `raster` or `partial` is queried.
    let drain_completed = {
        let state = Rc::clone(&state);
        let done_rx = Rc::clone(&done_rx);
        let versions = Rc::clone(&versions);
        let weak = win.as_weak();
        move || {
            let mut updated = false;
            while let Ok((key, pixels, partial)) = done_rx.borrow().try_recv() {
                let mut s = state.borrow_mut();
                if key.thumbnail {
                    s.thumb_cache.insert(key, pixels, partial);
                } else {
                    s.page_cache.insert(key, pixels, partial);
                    s.partial_pages.insert(key.page, partial);
                }
                let slot = key.page * 2 + usize::from(key.thumbnail);
                if let Some(v) = versions.row_data(slot) {
                    versions.set_row_data(slot, v.wrapping_add(1));
                }
                updated = true;
            }
            if updated {
                if let Some(w) = weak.upgrade() {
                    w.set_partial_notice(state.borrow().any_visible_partial());
                }
            }
        }
    };

    {
        let drain = drain_completed.clone();
        win.on_drain(move || {
            drain();
        });
    }

    // Wire `raster` callback
    {
        let state = Rc::clone(&state);
        let reqs = Arc::clone(&reqs);
        let wake_tx = wake_tx.clone();
        let drain = drain_completed.clone();
        win.on_raster(move |page, scale, thumb, _ver| {
            drain();
            let page = page.max(0) as usize;
            let mut s = state.borrow_mut();
            let key = RenderKey::new(page, scale, thumb, s.options);
            let cached = if thumb {
                s.thumb_cache.get(key)
            } else {
                s.page_cache.get(key)
            };
            if let Some((pixels, _)) = cached {
                return Image::from_rgba8(pixels);
            }
            if let Ok(mut q) = reqs.lock() {
                if q.request(key) {
                    let _ = wake_tx.send(());
                }
            }
            Image::default()
        });
    }

    // Wire `partial` callback
    {
        let state = Rc::clone(&state);
        let drain = drain_completed.clone();
        win.on_partial(move |page, scale, thumb, _ver| {
            drain();
            let page = page.max(0) as usize;
            let mut s = state.borrow_mut();
            let key = RenderKey::new(page, scale, thumb, s.options);
            if thumb {
                s.thumb_cache.get(key).map(|(_, p)| p).unwrap_or(false)
            } else {
                s.partial_pages.get(&page).copied().unwrap_or(false)
            }
        });
    }

    // Wire `scrolled` callback
    {
        let state = Rc::clone(&state);
        let weak = win.as_weak();
        win.on_scrolled(move |view_top, view_h, scale, gap| {
            let mut s = state.borrow_mut();
            let metrics = s.page_metrics();
            let mut visible = Vec::new();
            for (idx, m) in metrics.iter().enumerate() {
                let top = m.offset * scale + (idx as f32) * gap;
                let bottom = top + m.h * scale + gap;
                if bottom >= view_top && top <= view_top + view_h {
                    visible.push(idx);
                }
            }
            if let Some(&first) = visible.first() {
                if let Some(w) = weak.upgrade() {
                    w.set_current_page((first + 1) as i32);
                }
            }
            s.visible_pages = visible;
            if let Some(w) = weak.upgrade() {
                w.set_partial_notice(s.any_visible_partial());
            }
        });
    }

    // Wire `highlights`
    {
        let state = Rc::clone(&state);
        win.on_highlights(move |page, _mark| {
            let boxes = state.borrow().highlights_for_page(page.max(0) as usize);
            Rc::new(VecModel::from(boxes)).into()
        });
    }

    // Wire `select`
    {
        let state = Rc::clone(&state);
        let marks = Rc::clone(&marks);
        win.on_select(move |page, x, y, extend| {
            let p = page.max(0) as usize;
            state.borrow_mut().select(p, x, y, extend);
            if let Some(v) = marks.row_data(p) {
                marks.set_row_data(p, v.wrapping_add(1));
            }
        });
    }

    // Wire `copy`
    {
        let state = Rc::clone(&state);
        win.on_copy(move || {
            if let Some(text) = state.borrow().selected_text() {
                if let Ok(mut cb) = arboard::Clipboard::new() {
                    let _ = cb.set_text(text);
                }
            }
        });
    }

    // Wire `find`
    {
        let state = Rc::clone(&state);
        let marks = Rc::clone(&marks);
        let weak = win.as_weak();
        win.on_find(move |query, back| {
            let rtl_now = weak.upgrade().map(|w| w.get_rtl()).unwrap_or(false);
            let (page_idx, y, status) = state.borrow_mut().find(&query, back, rtl_now);
            if let Some(w) = weak.upgrade() {
                w.set_match_y(y);
                w.set_status(status.into());
            }
            for i in 0..marks.row_count() {
                if let Some(v) = marks.row_data(i) {
                    marks.set_row_data(i, v.wrapping_add(1));
                }
            }
            page_idx
        });
    }

    // Wire `activate` (links)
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
                        w.invoke_link(uri.into());
                    }
                }
            }
        });
    }

    // Wire `rotate-changed` and `invert-changed`
    {
        let state = Rc::clone(&state);
        let reqs = Arc::clone(&reqs);
        let versions = Rc::clone(&versions);
        let weak = win.as_weak();
        win.on_rotate_changed(move |rot| {
            if let Ok(mut q) = reqs.lock() {
                q.clear_all();
            }
            let mut s = state.borrow_mut();
            s.set_rotation(rot.max(0) as u16);
            let metrics = s.page_metrics();
            if let Some(w) = weak.upgrade() {
                if let Some(first) = metrics.first() {
                    w.set_paper_width(first.w);
                    w.set_paper_height(first.h);
                }
                w.set_sizes(Rc::new(VecModel::from(metrics)).into());
            }
            for i in 0..versions.row_count() {
                if let Some(v) = versions.row_data(i) {
                    versions.set_row_data(i, v.wrapping_add(1));
                }
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let reqs = Arc::clone(&reqs);
        let versions = Rc::clone(&versions);
        win.on_invert_changed(move |invert| {
            if let Ok(mut q) = reqs.lock() {
                q.clear_all();
            }
            state.borrow_mut().set_invert_paper(invert);
            for i in 0..versions.row_count() {
                if let Some(v) = versions.row_data(i) {
                    versions.set_row_data(i, v.wrapping_add(1));
                }
            }
        });
    }

    Ok(win)
}
