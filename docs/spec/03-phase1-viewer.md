# 03 — Phase 1: Read-Only Viewer (Bareed Attachment Viewer & Standalone)

**Milestone Goal:** Ship a fast, memory-safe, Arabic-native, read-only PDF viewer that embeds cleanly into **Bareed** (desktop, then mobile) and runs as a standalone desktop viewer—matching and exceeding the polish of `Nosos`, `Jadawel`, `Shara2e7`, and `Rosoom`.

---

## 1. Core Capabilities (Phase 1 Scope)

### 1.1 Opening & Parsing (`wathaeq-core`)
- **PDF Versions:** PDF 1.0 through PDF 2.0 (ISO 32000-1 & ISO 32000-2).
- **Lazy `xref` Loading:** Supports classic `xref` tables, `xref` streams (PDF 1.5+), object streams (`/ObjStm`), incremental update chains, and tolerant recovery for mildly malformed PDFs (leading garbage before `%PDF-`, minor offset drift) within strict security budgets.
- **Encrypted PDFs (Read-Only):**
  - Open owner-password-only encrypted PDFs automatically (empty user password).
  - Prompt for user password via host callback on user-password-protected PDFs (RC4-40/128, AES-128, AES-256 / R5 & R6). Never log passwords.
- **Page Geometry:** Accurate handling of `/MediaBox`, `/CropBox` (display default), `/Rotate` (0°/90°/180°/270°), mixed page sizes and orientations within the same PDF.
- **Document Metadata:** Title, Author, Subject, Keywords, Creator, Producer, CreationDate, ModDate, PDF version, page count, file size, PDF/A conformance indicator, encryption & security summary.

### 1.2 Rendering (`wathaeq-render`)
- **Full Visual Fidelity:** Vector paths, fills/strokes, clipping, gradients/shadings, transparency & blend modes, patterns, Form XObjects, embedded fonts (TrueType, OpenType/CFF, Type 1, Type 3, CIDFont Type 0/2), standard 14 font substitutes (bundled OFL/Apache-2.0 fonts), images (Flate, DCT/JPEG, JPX/JPEG2000, JBIG2, CCITT Fax, RunLength, LZW, SMask/alpha).
- **Read-Only Visual Display of Interactive Elements:**
  - Existing **AcroForm** fields rendered faithfully (using `/AP` appearance streams, with fallback synthesis when `/AP` is missing or `/NeedAppearances` is true).
  - Existing **Annotations** rendered (highlights, ink, shapes, stamps, text notes with hover/click popup inspection).
- **Cooperative Cancellation & Partial Reporting:**
  - `render_checked(&doc, page, scale, &cancel) -> Result<Rendered>` checks `&cancel` at operator-batch boundaries so scrolling quickly through a 500-page PDF never queues behind stale renders.
  - Reports `Rendered::partial` whenever budgets clip/omit content.
- **Dark Mode Reading:**
  - Default dark mode keeps the PDF paper white inside a dark chrome workspace (matching `Nosos` and `Bareed`).
  - Optional **"Night Reading / Invert Paper"** toggle (smart luminance inversion preserving image colors/hue while inverting page background & ink for comfortable night reading, off by default).

### 1.3 Navigation, Panels & Layout (`wathaeq-slint` & `wathaeq`)
- **Viewport Modes:** Continuous vertical scroll, single-page view, two-page spread (with optional cover page), Fit Width, Fit Page, Actual Size (`100%`), custom zoom (`25%`–`800%`), view-only rotate clockwise/counter-clockwise (`Ctrl+Shift+R`).
- **Sidebar Tabs (Collapsible, RTL-mirrored in Arabic):**
  1. **Thumbnails Rail:** Lazy background thumbnail rendering (`12 MiB` LRU cache), current-page indicator, partial-render warning badge, jump on click or arrow keys.
  2. **Outline / Bookmarks Tree:** Collapsible hierarchical `/Outlines` tree with jump-to-destination.
  3. **Attachments List (Read-Only):** Lists `/EmbeddedFiles` (filename, size, description) with safe explicit "Save attachment…" export (warns on dangerous extensions, never auto-opens).
  4. **Signatures & Security Panel:** Displays `SecurityReport` (neutralized scripts/actions) and read-only cryptographic signature status per signature field (signer CN, signing time, byte-range coverage, intact vs. modified/shadow-attack warning, certificate chain status).
- **RTL & Bilingual UI (EN / AR):**
  - `ViewerWindow::set_rtl(bool)` + CLI `--lang=ar|en` → `LC_ALL` → `LC_MESSAGES` → `LANG` → OS desktop locale → English fallback (exact `Nosos` precedence).
  - Right-aligned sidebar, mirrored toolbar/icons, RTL panning from right edge when zoomed horizontally, Arabic numerals/labels consistent with Bareed.

### 1.4 Text Extraction, Selection & Arabic-Aware Search
- **Logical Text Extraction:** Reconstructs reading order per page from glyph positions, `ToUnicode` CMaps, ActualText, and BiDi visual-to-logical reversal (correctly handling Arabic presentation forms `U+FB50..U+FDFF` / `U+FE70..U+FEFF` normalized back to logical Arabic codepoints while preserving exact visual bounding boxes for highlighting!).
- **Selection & Copy:** Click-drag selection, double-click word, triple-click line, `Ctrl+A` (page/document), `Ctrl+C` copies clean logical UTF-8 to OS clipboard.
- **Arabic-Aware Incremental Find (`Ctrl+F`):**
  - Background incremental indexing (visible pages first).
  - Normalizes case, Arabic diacritics (tashkeel), tatweel (`ـ`), alef/hamza/taa-marbuta/alef-maksura variants, and Eastern (`٠١٢٣٤٥٦٧٨٩`) / Western (`0123456789`) digits while mapping hit offsets back to exact glyph boxes on the page.
  - Displays `"match X of Y"` (`"النتيجة X من Y"`), `Enter` / `Shift+Enter` / Previous / Next navigation, auto-scroll to active match (`match-y`).

### 1.5 Links, Printing & Accessibility
- **Links:** Hover tooltip showing destination (page number or classified external URL); click emits `link(target)` to host (`Bareed` applies its link-safety policy; standalone prompts or opens via OS default browser after scheme check).
- **Print (Standalone):** Rasterize pages to OS print pipeline (or print-to-PDF) with page range selection, scale-to-fit, and orientation.
- **Keyboard & Screen Readers:** Full keyboard navigation (`PageUp`/`PageDown`/`Home`/`End`, `Ctrl+`/`-`/`0`, `Ctrl+F`, `Ctrl+G` jump to page, `Ctrl+C`, `Escape`, Tab focus rings), ARIA/AccessKit accessible names in EN and AR.

---

## 2. Embeddable Slint Component Contract (`wathaeq-slint`)

Mirrors `nosos-slint::ViewerWindow` and `DocumentViewer` so Bareed integrates Wathaeq with minimal glue:

```slint
export struct PageSize { width: length, height: length }
export struct Highlight { page: int, x: float, y: float, w: float, h: float, active: bool }
export struct OutlineEntry { title: string, page: int, depth: int, expanded: bool, has-children: bool }

export component WathaeqViewer {
    in property <int> pages;
    in property <[PageSize]> sizes;
    in property <[int]> versions;          // bumped when async raster completes
    in property <[int]> marks;             // 0 = normal, 1 = partial render warning
    in-out property <bool> dark;
    in-out property <bool> invert-paper;
    in-out property <bool> rtl;
    in-out property <float> zoom;          // 0.0 = fit width
    in-out property <int> rotation;        // 0, 90, 180, 270
    in property <bool> partial-notice;
    in property <string> status;
    in property <string> security-badge;   // e.g. neutralized JS or signature status
    in property <string> error-text;
    in property <float> match-y;
    in property <[OutlineEntry]> outline;

    pure callback raster(int, float, bool) -> image;   // (page, scale, thumbnail)
    pure callback partial(int) -> bool;
    pure callback highlights(int) -> [Highlight];
    callback scrolled(float, float);
    callback select(int, float, float, float, float);
    callback copy();
    callback find(string, int);
    callback jump-to-page(int);
    callback activate(int, float, float);              // click link / annotation popup
    callback link(string);
    callback about();
}
```

### Worker & Cache Architecture (`Session`)
- `Session::open(bytes, limits)` runs on a background worker thread and moves the opened document handle to the Slint session.
- `Requests` queue coalesces requests per `(page, is_thumbnail)`, cancels superseded scales via `Arc<AtomicBool>`, and prioritizes the most recent viewport request (LIFO).
- LRU caches enforce `96 MiB` for full pages and `12 MiB` for thumbnails, always keeping the currently visible page resident.
- Synchronous `Session::raster` adapter remains available for headless tests and custom hosts.

---

## 3. Standalone CLI (`wathaeq`)

```sh
wathaeq report.pdf
wathaeq --lang=ar contract.pdf
wathaeq --render-png out.png --page 1 --scale 2.0 report.pdf
```

- Includes `AboutSlint` in the About dialog (meeting Slint's royalty-free license terms).
- Supports drag-and-drop PDF opening, multiple document tabs (standalone), recent files list (opt-in, local-only), and password unlock dialog.
