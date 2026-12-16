# 01 — Architecture & Engine Selection

## 1. Crate Workspace Layout

Wathaeq mirrors the Maktab suite (`Nosos`, `Jadawel`, `Shara2e7`, `Rosoom`) so **Bareed** desktop, **Bareed Mobile**, and the standalone Wathaeq desktop app share one core without GUI coupling:

```text
Wathaeq/
├── wathaeq-core/    # Pure-Rust, zero-GUI PDF engine:
│                    #   - Pre-parse security gate & resource budgeter
│                    #   - Lazy xref / indirect object graph & incremental revision tracker
│                    #   - Page tree, geometry (MediaBox/CropBox/Rotate), outlines, metadata, embedded files
│                    #   - Text extraction (logical order + BiDi + glyph bounding boxes) & Arabic-aware search
│                    #   - Read-only AcroForm, annotation & link model + classify_link()
│                    #   - Cryptographic signature parser & PAdES verification (Phase 1 read-only; Phase 3 signing)
│                    #   - Command-based edit model, undo/redo, incremental writer & content-stream editor (Phases 2-5)
├── wathaeq-render/  # Pure-Rust CPU rasterizer:
│                    #   - Hayro-backed page/tile interpreter & rasterizer (#![forbid(unsafe_code)])
│                    #   - Cooperative cancellation (&AtomicBool) & drawing-work / pixel budgets
│                    #   - Rendered { pixmap, partial } degradation reporting (matching nosos-render)
│                    #   - Deterministic golden PNG rendering & optional dark-mode paper/contrast filter
├── wathaeq-slint/   # Embeddable Slint =1.19.1 component (`WathaeqViewer` in ui/viewer.slint):
│                    #   - Coalescing LIFO background render worker (cancels stale/off-screen scales)
│                    #   - Bounded LRU caches (96 MiB pages, 12 MiB thumbnails)
│                    #   - WCAG AA light/dark theme, EN/AR RTL layout, keyboard shortcuts, accessibility
│                    #   - Zero forced desktop winit dependency (mobile-embeddable)
├── wathaeq/         # Standalone desktop binary:
│                    #   - winit software renderer, CLI (`wathaeq file.pdf`, `--lang=ar|en`, `--render-png`)
│                    #   - AboutSlint dialog, OS print integration, file-backed tracing logs
└── fuzz/            # cargo-fuzz targets (attachment parser, content stream, xref recovery)
```

All Wathaeq crates enforce `#![forbid(unsafe_code)]`.

---

## 2. PDF Engine Evaluation & Decision

| Candidate | License | Memory Safety | Binary / Build | Capabilities | Verdict |
| --- | --- | --- | --- | --- | --- |
| **Hayro** (`hayro-syntax`, `hayro-interpret`, `hayro`) | MIT OR Apache-2.0 | 100% pure Rust (`#![forbid(unsafe_code)]`) | Zero C/C++ toolchain; compiles to desktop, mobile, and WASM | Comprehensive PDF 1.7/2.0 rendering, built-in pure-Rust JPEG2000/JBIG2/CCITT, embeddable Base-14 font substitutes, backed by pdf.js & PDFBox test corpuses | **Selected for Rendering (`wathaeq-render`)** |
| **Pure-Rust Object Engine** (`wathaeq-core` + `pdf-writer` / `lopdf` patterns) | MPL-2.0 / MIT / Apache-2.0 | 100% pure Rust | Zero C/C++ | Full control over security budgets, lazy `xref`, incremental updates (preserving byte ranges for PAdES signatures), form/annotation writing, true content-stream redaction | **Selected for Core & Editing (`wathaeq-core`)** |
| **`nosos-text`** (`Hamza-Labs-Core/Nosos`) | MPL-2.0 | Pure Rust (`rustybuzz` + `unicode-bidi`) | Already in Maktab | Arabic/Latin BiDi shaping, deterministic OFL font fallback, kashida, visual carets — used for AcroForm appearance streams, annotations, and Phase 4 in-place text editing | **Selected for Editing Text Shaping** |
| **PDFium** (`pdfium-render`) | BSD-3 / Apache-2.0 | Large C++ codebase (historical CVE surface) | Requires prebuilt C++ shared/static binaries per OS/arch (~20–30 MB), complicates mobile & cross-compilation | Gold-standard rendering fidelity | **Not default; optional benchmark oracle only** |
| **Poppler** | GPL-2.0 / GPL-3.0 | C++ | Native C++ | Broad rendering | **Rejected (GPL incompatible with MPL-2.0)** |
| **MuPDF / Ghostscript / iText** | AGPL-3.0 | C / Java | Native | Broad | **Rejected (AGPL incompatible with MPL-2.0)** |

### Why Hayro + Pure-Rust Core Wins for Wathaeq
1. **Unmatched security:** Eliminating C/C++ from PDF parsing, image decoding (JBIG2/JPEG2000/CCITT—historically the #1 source of zero-click PDF RCEs like FORCEDENTRY), and rasterization eliminates memory-corruption exploits by construction.
2. **True Maktab consistency:** `wathaeq-core`, `wathaeq-render`, and `wathaeq-slint` compile identically to `Nosos`, `Jadawel`, `Shara2e7`, and `Rosoom` on Windows, macOS, Linux, iOS, and Android with a single `cargo build --locked`.
3. **Full control over editing & signatures:** Separating read/render (`hayro`) from Wathaeq's own byte-preserving incremental object graph (`wathaeq-core`) means saving a form field or PAdES signature never corrupts untouched streams or invalidates prior signatures.
4. **Closing Hayro gaps iteratively:** Where rare PDF edge cases exist (e.g., encrypted PDFs, uncommon non-embedded CID fonts, knockout transparency groups), `wathaeq-core` decrypts streams in pure Rust (`aes` / `sha2` / `md-5` / `rc4` RustCrypto crates) before passing decrypted bytes/objects to `wathaeq-render`, and bundles open-licensed CJK/Arabic/Latin fallback fonts (`Noto`, `Liberation`, `Carlito`, `Caladea`).

---

## 3. Performance Architecture & Budgets

Wathaeq is engineered to feel dramatically faster and lighter than Adobe Acrobat:

| Metric | Target Budget | Mechanism |
| --- | --- | --- |
| **Cold desktop startup** | `< 150 ms` | Static Rust binary, zero JVM/Electron/CEF, zero cloud sync daemons |
| **Open 1,000-page PDF** | `< 50 ms` to first visible page | Lazy `xref` parsing; only `/Catalog`, `/Pages` metadata, and page 1 decoded up front |
| **Page pan / zoom** | 60–120 fps, zero UI stalls | Background worker pool; LIFO coalescing queue cancels stale off-screen/old-scale jobs immediately |
| **Large/HiDPI zoom** | Instant visual feedback | Progressive tiled rendering (low-res cached preview → sharp HiDPI viewport tiles at 256×256 or 512×512) |
| **Memory footprint** | Bounded LRU: `96 MiB` page cache, `12 MiB` thumbnail cache | Evicts off-screen pages (retaining ±1 neighbor pages and always ≥1 visible page) |
| **Incremental save (form / sign)** | `< 10 ms` on a 200 MiB PDF | Appends only modified objects + incremental `xref` + trailer without rewriting earlier bytes |
| **Full-text search** | Non-blocking incremental results | Background page-by-page text indexer prioritizing visible pages first |

---

## 4. Host Integration Contract (Bareed Desktop & Bareed Mobile)

Following `nosos-slint` and `jadawel-slint`:
- **No GUI in `wathaeq-core` or `wathaeq-render`:** Hosts can call `wathaeq_core::open(bytes, &limits)` and `wathaeq_render::render_checked(&doc, page, scale, &cancel)` directly for thumbnails, preview cards, or headless tests.
- **No forced `winit` in `wathaeq-slint`:** `wathaeq-slint` exports `WathaeqViewer` (`ui/viewer.slint`) and `Session` without forcing a desktop backend so Bareed Mobile can embed the same component.
- **Zero autonomous side effects:** Inside the viewer, no URL opens automatically, no external file launches, and no network request is ever made. Link clicks emit a typed `LinkTarget` callback to the host, accompanied by `classify_link()` so Bareed applies its phishing/domain policy.
- **Degradation contract:** Whenever resource limits clip or omit part of a page, `Rendered::partial == true` triggers a bilingual warning banner above the viewport and marks the affected thumbnail in the rail—identical to `Nosos`.

---

## 5. Observability (Tracing & File Logging)

- All crates emit structured `tracing` spans and events (`open`, `security_gate`, `xref_parse`, `decrypt`, `text_extract`, `render_page`, `render_tile`, `incremental_save`, `redact`, `sign`, `verify_sig`) with page index, object count, elapsed time, and budget counters.
- Standalone `wathaeq` writes rotating diagnostic logs to the OS app-data log directory (never logging document contents, passwords, form values, or private key material).
- Embedded hosts (`Bareed`) inherit tracing events through their existing `tracing` subscriber.
