# 04 — Phase 2: Page Organization & Export

**Milestone Goal:** Deliver fast, lossless object-graph PDF manipulation and export—the everyday Acrobat Organize Pages workflow—without ever re-encoding untouched page content streams or degrading vector quality.

---

## 1. Lossless PDF Writer Foundation (`wathaeq-core::writer`)

Phase 2 introduces Wathaeq's pure-Rust PDF serializer with two save modes:
- **Incremental Save (default for edits to existing/signed PDFs):** Appends only dirty/new indirect objects + incremental `xref` stream/table + updated trailer, leaving original byte ranges intact.
- **Full Rewrite / Garbage-Collected Save ("Save As" / Compact):** Rewrites reachable objects from `/Catalog`, renumbers cleanly, drops unreachable deleted pages/objects, compresses `xref` and object streams (`/ObjStm`), and preserves metadata/outlines/AcroForms.
- **Command-Pattern Undo / Redo:** Every operation produces an invertible `EditCommand` on the in-memory `DocumentPatch` layer; nothing mutates the source file on disk until the user explicitly saves (with atomic write-to-temp + rename).

---

## 2. Page Organization Features (Acrobat Parity)

- **Grid Organizer View:** Full-window draggable thumbnail grid with multi-select (`Shift+Click`, `Ctrl+Click`, `Ctrl+A`, range selection like `1-5, 8, 12-15`, even/odd pages).
- **Reorder & Move:** Drag-and-drop pages within a document or across open document tabs.
- **Rotate Permanently:** Rotate selected pages 90° CW / 90° CCW / 180° (updates `/Rotate` cleanly).
- **Delete & Extract:** Remove selected pages or extract selected pages into a new PDF (preserving bookmarks pointing to extracted pages and pruning dangling destinations).
- **Merge / Combine Files:** Combine multiple PDFs (and images: PNG, JPEG, WebP, TIFF) into one PDF with drag-to-order, page-range selection per input file, and automatic top-level bookmark creation per merged file.
- **Split Document:** Split by page count (every N pages), by target file size (MB budget), by top-level bookmarks, or by custom page ranges.
- **Insert Pages:** Insert blank pages (Letter, A4, Legal, custom size), insert from another PDF, or insert images scaled to fit with margin control.
- **Crop & Page Boxes:** Interactive visual crop rectangle updating `/CropBox` (and optional permanent content clipping in Phase 4); apply to single page, range, even/odd, or all pages.
- **Replace Pages:** Swap page visuals from another PDF while preserving existing annotations, links, and bookmarks on the target pages.
- **Page Labels:** Edit logical page numbering (`i, ii, iii`, `1, 2, 3`, `A-1`, Arabic-Indic numerals) via `/PageLabels`.

---

## 3. Overlays: Headers, Footers, Watermarks, Backgrounds & Bates Numbering

Implemented as non-destructive marked-content Form XObjects (`/OC` optional content / artifact tags) so they can be updated or removed cleanly later:
- **Headers & Footers:** Left / Center / Right slots (mirrored for RTL Arabic documents), dynamic tokens (`<<Page>>`, `<<TotalPages>>`, `<<Date>>`, `<<HijriDate>>`, `<<Filename>>`), custom font (via `nosos-text`), size, color, margins, page-range filter, and shrink-to-avoid-overlap option.
- **Watermarks & Backgrounds:** Text or image (PNG/SVG/PDF) watermark above or behind page content, rotation angle, opacity (`ExtGState /ca`), scale, tile mode, and screen/print visibility flags.
- **Bates Numbering (Legal / Enterprise Parity):** Sequential prefix + zero-padded counter + suffix across single or multi-file batches, preserving exact numbering logs and supporting clean removal/re-stamping.

---

## 4. Export & Printing

- **Export Pages to Images:** PNG, JPEG, WebP at configurable DPI (`72`–`600` DPI), transparent or white background, single page or batch range.
- **Export Text:** Plain UTF-8 text (preserving logical reading order and Arabic BiDi), or structured Markdown/HTML text dump.
- **Extract All Images:** Export embedded raster images losslessly where possible (direct JPEG pass-through) or decoded PNG.
- **Print & Booklet Print:** Page scaling (Fit, Actual, Shrink oversized, Custom %), multiple pages per sheet (N-up: 2, 4, 6, 9), booklet imposition, grayscale toggle, and print-with/without-annotations selector.
