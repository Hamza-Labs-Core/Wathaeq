# 06 — Phase 4: True Redaction & In-Place Content Editing

**Milestone Goal:** Deliver the two hardest Acrobat Pro capabilities—**cryptographically verifiable destructive redaction** and **in-place text & object editing** with first-class Arabic/RTL and subsetted-font support.

---

## 1. True Destructive Redaction (Security-First)

Drawing a black rectangle over text is a notorious privacy disaster. Wathaeq's redaction engine operates directly on the PDF content stream, Form XObjects, images, annotations, and metadata:

### 1.1 Redaction Workflow
1. **Mark for Redaction:**
   - Select text ranges or draw arbitrary rectangular regions (or mark entire pages).
   - **Search & Redact:** Find all occurrences of words, regex patterns, emails, phone numbers, national IDs, credit card numbers, or IBANs (including Arabic/Eastern-digit matches) and mark them in one click.
   - Customizable redaction overlay appearance (fill color, optional overlay code text like `[REDACTED]` / `[محجوب]` or exemption code).
2. **Apply Redactions (Irreversible, Always Prompts "Save As" or Confirmation):**
   - **Text Removal:** Parses page content streams and nested Form XObjects; for every text-showing operator (`Tj`, `TJ`, `'`, `"`), computes exact per-glyph bounding boxes in user space. Splits text runs at glyph boundaries so **only** glyphs intersecting the redaction rect are deleted, preserving surrounding glyph positions (`Td`/`TJ` offsets) accurately.
   - **Vector Removal:** Clips or drops vector paths/shadings intersecting the redaction rect.
   - **Image Pixel Scrubbing:** For any raster image overlapping a redaction rect, decodes the image, paints the intersecting pixel sub-rectangle solid with the redaction fill color, and re-encodes the image (guaranteeing redacted pixels do not survive in the underlying raster!).
   - **Annotations & Form Fields:** Removes or redacts overlapping annotations, widget values, and appearance streams.
   - **Non-Incremental Full Rewrite:** Redaction ALWAYS performs a full garbage-collected rewrite (never an incremental append!) so deleted objects and earlier revisions cannot be recovered from prior bytes in the file.
3. **Post-Redaction Verification Gate:**
   - Automatically re-parses the output PDF and verifies **zero extracted text or image pixels from the original region remain** inside every redacted rectangle before finalizing the save.

### 1.2 Document Sanitizer ("Inspect & Clean")
One-click privacy audit and removal before sharing any PDF:
- Document Info dictionary & XMP metadata streams
- Hidden text layers, invisible OCR text, off-page cropped content (permanently clip to `/CropBox`)
- Comments, annotations, form fields, embedded attachments
- JavaScript actions, external links, launch actions, thumbnails, deleted incremental history (flatten to single clean revision)

---

## 2. In-Place Content-Stream Editing

### 2.1 Text Block Reconstruction & In-Place Editing
- **Layout Reconstruction:** Groups raw glyph runs into editable lines and paragraphs using baseline alignment, line spacing, font/style continuity, column boundaries, and reading direction (LTR/RTL).
- **Direct Editing:** Click any text block to edit words, change font family/size/weight/color, adjust alignment, line spacing, bold/italic/underline, or reflow within the bounding frame without disturbing unrelated page elements.
- **Subsetted-Font Handling:**
  - Detects when the original embedded font lacks glyphs for newly typed characters.
  - Automatically resolves a metric-compatible system or bundled OFL font (via `nosos-text`), embeds only the needed subset cleanly into the PDF, and re-shapes the edited paragraph.
- **First-Class Arabic & BiDi Editing (`nosos-text`):**
  - Decodes visual PDF glyph streams back to logical Unicode (normalizing presentation forms), edits in logical UTF-8 with true BiDi visual caret movement, re-shapes with `rustybuzz` (ligatures, joining forms, tashkeel, optional kashida justification), and emits clean CIDFont Type 0 + `ToUnicode` CMap streams so the edited Arabic text remains 100% searchable and copyable!
- **Add New Text / Paragraphs:** Insert new flowing text blocks directly into page content streams (distinct from `/FreeText` annotations).

### 2.2 Image & Vector Object Editing
- Select, move, resize, rotate, flip, crop (permanent pixel crop), replace, or delete embedded images on a page.
- Insert new images (PNG with alpha `/SMask`, JPEG pass-through, WebP, SVG converted to crisp PDF vector paths!).
- Select, move, recolor, or delete simple vector shapes/lines.

### 2.3 Link & Bookmark Editing
- Create, edit, resize, and delete clickable `/Link` regions (internal page/zoom destination or validated external URL).
- Full Outline/Bookmarks editor: add, rename, reorder, nest/unnest, set target destination/zoom, and auto-generate bookmarks from detected heading styles.
