# Wathaeq (وثائق) — Master Specification

**Project:** Wathaeq (*وثائق* — "documents")  
**Suite:** Maktab Arabic-native office suite (`Bareed`, `Nosos`, `Jadawel`, `Shara2e7`, `Rosoom`, `Wathaeq`)  
**License:** MPL-2.0 (enforced by [`deny.toml`](../deny.toml) — zero GPL/AGPL dependencies)  
**Product Goal:** *Acrobat parity, better security, better performance, free.*  
**Delivery Strategy:** Read-only viewer first (embeddable in **Bareed** desktop and **Bareed Mobile**, plus standalone desktop app), then incremental Acrobat-parity editing phases built on the same pure-Rust object model.

---

## Design Principles

1. **Viewer First, Editor-Ready Core:** Every data structure in `wathaeq-core` is designed from Phase 1 to preserve raw object IDs, byte ranges, and incremental update boundaries so Phase 2–5 editing never requires rewriting the reader.
2. **Security by Construction:** Untrusted PDF email attachments are the primary threat model. Zero embedded JavaScript, zero XFA scripting, zero automatic external fetches or launch actions, `#![forbid(unsafe_code)]` across Wathaeq crates and pure-Rust PDF decoding/rendering, strict decompression/object/memory/pixel budgets, and explicit `Rendered::partial` degradation reporting.
3. **Performance Over Bloat:** Cold startup under `150 ms`, lazy `xref` parsing (instant open on multi-thousand-page PDFs), off-thread coalescing tile/page rendering with cooperative cancellation and bounded LRU RAM caches, and millisecond incremental saves for form fills and signatures.
4. **Arabic-Native & Bilingual First-Class:** Full English (LTR) and Arabic (RTL) interface, Arabic-aware text extraction and search (folding diacritics, tatweel, hamza forms, and Eastern/Western digits while preserving exact character offsets), and full BiDi/Arabic shaping via `nosos-text` for form filling, annotations, and in-place text editing.
5. **Strict License Hygiene:** MPL-2.0 for Wathaeq; permissive/MPL-2.0 dependencies only (verified in CI by `cargo-deny`), open-licensed Base-14 font substitutes (SIL OFL / Apache-2.0), and Slint royalty-free compliance.
6. **Observability & TDD:** Structured tracing and file-backed diagnostics across parsing, security rejections, rendering, and saves; every feature and security boundary backed by failing-first tests, golden PNG comparisons, adversarial fixtures, and `cargo-fuzz` targets.

---

## Specification Index

1. [**01 — Architecture & Engine Selection**](spec/01-architecture.md)
2. [**02 — Security Model & Resource Budgets**](spec/02-security-model.md)
3. [**03 — Phase 1: Read-Only Viewer (Bareed & Standalone)**](spec/03-phase1-viewer.md)
4. [**04 — Phase 2: Page Organization & Export**](spec/04-phase2-pages-and-export.md)
5. [**05 — Phase 3: Forms, Annotations & Cryptographic Signing**](spec/05-phase3-forms-annotations-signing.md)
6. [**06 — Phase 4: True Redaction & In-Place Content Editing**](spec/06-phase4-editing-and-redaction.md)
7. [**07 — Phase 5: Pro Workflows (OCR, PDF/A, Compare, Optimize, Accessibility)**](spec/07-phase5-pro-workflows.md)
8. [**08 — Verification, TDD, Fuzzing & CI**](spec/08-verification-and-tdd.md)

---

## Acrobat Parity Matrix (Target Coverage)

| Capability Area | Phase 1 (Viewer) | Phase 2 (Pages) | Phase 3 (Forms/Sign) | Phase 4 (Edit/Redact) | Phase 5 (Pro) |
| --- | :---: | :---: | :---: | :---: | :---: |
| Fast multi-page viewing, zoom, rotate, dark mode | ✅ | ✅ | ✅ | ✅ | ✅ |
| Thumbnails, outline/bookmarks, attachments list | ✅ | ✅ | ✅ | ✅ | ✅ |
| EN + Arabic RTL text selection, copy & search | ✅ | ✅ | ✅ | ✅ | ✅ |
| Read-only AcroForm, annotation & signature inspection | ✅ | ✅ | ✅ | ✅ | ✅ |
| Untrusted-attachment security gate & link classifier | ✅ | ✅ | ✅ | ✅ | ✅ |
| Merge, split, reorder, rotate, crop, extract, delete | — | ✅ | ✅ | ✅ | ✅ |
| Headers, footers, page numbers, watermarks, Bates | — | ✅ | ✅ | ✅ | ✅ |
| Export to PNG/JPEG/text & print / booklet print | Print + PNG | ✅ | ✅ | ✅ | ✅ |
| Fill & save AcroForms (incremental save) | — | — | ✅ | ✅ | ✅ |
| Create/edit AcroForm fields & safe declarative math | — | — | ✅ | ✅ | ✅ |
| Full annotation & markup suite (highlight, ink, notes, shapes, stamps) | — | — | ✅ | ✅ | ✅ |
| Handwritten & cryptographic PAdES digital signatures + LTV | Verify only | Verify only | ✅ | ✅ | ✅ |
| Password protection (AES-256) & permissions | Open encrypted | Open encrypted | ✅ | ✅ | ✅ |
| True destructive redaction & document sanitizer | — | — | — | ✅ | ✅ |
| In-place text, image, link & bookmark editing | — | — | — | ✅ | ✅ |
| Offline OCR (searchable PDF from scans) | — | — | — | — | ✅ |
| PDF/A-1b/2b/3b/4 conversion & validation | — | — | — | — | ✅ |
| Visual & textual PDF comparison | — | — | — | — | ✅ |
| Optimize / compress / linearize for web | — | — | — | — | ✅ |
| Tagged PDF / PDF/UA accessibility checker & editor | — | — | — | — | ✅ |
