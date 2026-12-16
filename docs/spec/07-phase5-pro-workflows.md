# 07 — Phase 5: Pro Workflows (OCR, PDF/A, Compare, Optimize, Accessibility)

**Milestone Goal:** Complete full Acrobat Pro feature parity—all 100% local, offline, private, and free.

---

## 1. Offline Local OCR (Searchable PDFs from Scans)

- **Zero Cloud Uploads:** Runs strictly on-device (opt-in downloadable open-weight models stored in user app data, keeping the base Wathaeq binary tiny).
- **Languages:** First-class **Arabic** and **English** (plus multilingual / mixed Arabic+English pages) with automatic deskew, orientation detection, and noise cleanup.
- **Engine Options (Permissive Licenses Only):** Pure-Rust ONNX Runtime (`ort` / `tract`, MIT/Apache-2.0) running open Apache-2.0/MIT OCR models (e.g., PaddleOCR / TrOCR / Tesseract-compatible Apache-2.0 pipelines), emitting standard PDF invisible text rendering mode (`3 Tr`) precisely aligned behind the scanned page image with accurate `ToUnicode` CMaps.
- **Outputs:**
  - Searchable image-over-text PDF (preserves original scan visuals byte-for-byte).
  - Clean text / Markdown export.
  - Batch OCR across folders or page ranges with progress & cancellation.

---

## 2. PDF/A Archival Conversion & Validation

- **Supported Profiles:** PDF/A-1b, PDF/A-2b, PDF/A-2u, PDF/A-3b, PDF/A-4 (ISO 19005).
- **Validator:** Built-in pure-Rust rule engine checking:
  - All fonts embedded (including Base-14 substitutes) with valid `/Widths` and `ToUnicode` CMaps (for `-2u` / `-4`)
  - Device-independent color spaces (embed sRGB ICC profile + `/OutputIntent`)
  - Valid XMP metadata packet matching Info dictionary and declaring `pdfaid:part` / `pdfaid:conformance`
  - Forbidden features absent (encryption, JavaScript, launch actions, LZW in PDF/A-1, external streams, audio/video)
- **One-Click Convert to PDF/A:** Automatically strips forbidden active content, embeds missing Base-14/fallback fonts, attaches sRGB OutputIntent, fixes XMP metadata, and re-validates before saving.

---

## 3. Compare Two PDFs

- **Side-by-Side & Overlay Diff View:** Synchronized dual-pane scrolling comparing Document A vs. Document B.
- **Textual Diff:** Logical text extraction + diff highlighting insertions, deletions, and formatting/style changes (Arabic & English).
- **Visual Pixel Diff:** Renders matched pages at controlled DPI and highlights visual regressions (moved images, changed numbers, altered signatures, layout shifts) with configurable sensitivity.
- **Export Comparison Report:** Generates a summary PDF listing every detected difference with clickable jumps.

---

## 4. Optimize, Compress & Linearize

- **Lossless Optimization:** Recompress uncompressed streams with Flate, deduplicate identical fonts/images/XObjects by content hash, remove unused indirect objects, pack indirect objects into `/ObjStm` + `/XRef` streams, strip optional thumbnails/metadata.
- **Controlled Image Downsampling & Recompression:** Configurable presets (*Screen 150 DPI*, *Print 300 DPI*, *Custom*), JPEG/Flate/JBIG2 re-encoding for color, grayscale, and monochrome scans—with live before/after file-size preview.
- **Web Linearization ("Fast Web View"):** Reorders objects so page 1 renders from the first byte range over HTTP range requests.

---

## 5. Accessibility & Tagged PDF (PDF/UA)

- **Structure Tree Viewer & Editor:** Inspect and edit the `/StructTreeRoot` tag hierarchy (`<Document>`, `<H1>`–`<H6>`, `<P>`, `<Table>`, `<Figure>`, `<Artifact>`).
- **Reading Order Tool:** Visual overlay numbering reading order blocks; drag to fix reading order (including RTL Arabic tables and multi-column layouts).
- **Alt-Text Editor:** Audit and set `/Alt` text for all `<Figure>` elements.
- **Accessibility Checker (PDF/UA-1 / WCAG):** Reports missing title, missing `/Lang` (e.g., `ar`, `en`), untagged content, missing table headers, missing alt-text, low-contrast text, and broken tab order.

---

## 6. Batch Actions & Automation (Safe, Declarative)

- Reusable local **Action Workflows** (e.g., *"Sanitize → Apply Bates → Convert to PDF/A-2b → Watermark"*) runnable over a folder of PDFs from GUI or CLI (`wathaeq batch ...`), with structured JSON/text audit logs and zero arbitrary scripting risk.
