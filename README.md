<img src="assets/logo.svg" alt="Wathaeq logo" width="64" height="64">

# Wathaeq · وثائق

[![Made with Slint](https://slint.dev/logo/MadeWithSlint-logo-light.svg)](https://slint.dev/)

**Wathaeq** (*وثائق*, Arabic for "documents") is the PDF viewer and full Acrobat-parity PDF editor in the **Maktab** Arabic-native office suite alongside **Nosos** (documents & shared `nosos-text` engine), **Jadawel** (spreadsheets), **Shara2e7** (presentations), and **Rosoom** (drawings).

**Thesis:** *Acrobat parity, better security, better performance, free.*

Like the rest of Maktab, Wathaeq starts with a **security-hardened, read-only desktop attachment viewer** embeddable in **Bareed** (and then **Bareed Mobile**), built in **100% pure Rust** (`#![forbid(unsafe_code)]`, zero C/C++ parser attack surface, zero GPL/AGPL dependencies), and grows cleanly through every Acrobat capability—from page organization, AcroForms, annotations, and cryptographic PAdES signatures to true destructive redaction, in-place Arabic/Latin text editing, offline OCR, and PDF/A archival.

---

## Roadmap

1. **Phase 1 — Read-Only Desktop & Bareed Attachment Viewer (First Milestone):**
   Pure-Rust PDF viewer embeddable in **Bareed** (and standalone desktop binary) with lazy `xref` loading, async bounded rendering, thumbnails rail, bookmarks/outline, read-only AcroForm & annotation rendering, cryptographic signature verification status, EN/AR bilingual UI, Arabic-aware search & text selection, zoom/rotate/dark mode, untrusted link classification, and strict attachment security budgets.
2. **Phase 1.5 — Mobile Viewer:**
   Embed `wathaeq-core` + `wathaeq-render` + `wathaeq-slint` (no forced desktop `winit` backend) in **Bareed Mobile** with touch panning, pinch zoom, and low-memory tiled rendering.
3. **Phase 2 — Page Organization & Export:**
   Lossless object-graph operations: merge, split, reorder, rotate, crop, extract, delete, insert blank/image pages, headers/footers/watermarks/Bates numbering, and PNG/JPEG/text/print export.
4. **Phase 3 — Forms, Annotations & Cryptographic Signing:**
   Full AcroForm filling & form designer (with safe declarative calculations—no arbitrary JavaScript), complete PDF annotation suite, handwritten + **PAdES cryptographic digital signatures** via lossless incremental updates, and AES-256 encryption & permissions.
5. **Phase 4 — True Redaction & In-Place Content Editing:**
   Destructive content-stream redaction (removing underlying glyphs, vectors, and pixels—never black-box overlays), one-click metadata/hidden-object sanitizer, and in-place text & image editing with subsetted-font fallback and full Arabic/RTL shaping via `nosos-text`.
6. **Phase 5 — Pro Workflows (OCR, PDF/A, Compare, Optimize, Accessibility):**
   Offline local OCR generating searchable PDFs, PDF/A-1b/2b/3b/4 conversion & validation, visual + textual PDF comparison, stream/image compression & linearization, Tagged PDF / PDF/UA accessibility tooling, and batch workflows.

---

## Planned Workspace Architecture

```text
Wathaeq/
├── wathaeq-core/    # Pure-Rust GUI-free PDF security scanner, lazy xref/object reader,
│                    # document model, text extraction, Arabic-aware search, outline,
│                    # link classifier, signature verifier, and (Phases 2-5) incremental
│                    # writer & content-stream editor.
├── wathaeq-render/  # Pure-Rust bounded CPU rasterizer (Hayro-based, zero C++),
│                    # cooperative cancellation, Rendered::partial reporting,
│                    # tiled/HiDPI rendering, and golden PNG verification.
├── wathaeq-slint/   # Embeddable Slint 1.19.1 WathaeqViewer component & coalescing
│                    # background Session matching Bareed's light/dark theme & RTL UI.
├── wathaeq/         # Standalone desktop application (winit software renderer + CLI).
├── fuzz/            # cargo-fuzz targets for untrusted PDF attachments.
├── deny.toml        # cargo-deny license policy (MPL-2.0 + permissive only).
└── docs/            # Complete specifications, security model, and verification plan.
```

---

## Specifications

Start at [`docs/SPEC.md`](docs/SPEC.md) for the full specification suite:

| Document | Scope |
| --- | --- |
| [`docs/spec/01-architecture.md`](docs/spec/01-architecture.md) | Crate boundaries, engine evaluation (Hayro vs PDFium vs Poppler/MuPDF), performance budgets, Bareed desktop/mobile integration |
| [`docs/spec/02-security-model.md`](docs/spec/02-security-model.md) | Threat model, zero-JS / zero-XFA-script policy, untrusted action/URL blocking, resource budgets, true redaction, fuzzing |
| [`docs/spec/03-phase1-viewer.md`](docs/spec/03-phase1-viewer.md) | **Phase 1: Read-Only Viewer** (Bareed attachment viewer + standalone app, UI/UX, Arabic RTL, Slint contract) |
| [`docs/spec/04-phase2-pages-and-export.md`](docs/spec/04-phase2-pages-and-export.md) | **Phase 2:** Page organization, merge/split/rotate/crop, headers/watermarks/Bates, export & print |
| [`docs/spec/05-phase3-forms-annotations-signing.md`](docs/spec/05-phase3-forms-annotations-signing.md) | **Phase 3:** AcroForm filling & builder, safe declarative formulas, annotations, PAdES cryptographic signing, encryption |
| [`docs/spec/06-phase4-editing-and-redaction.md`](docs/spec/06-phase4-editing-and-redaction.md) | **Phase 4:** Destructive redaction, document sanitizer, in-place text/image/link editing with `nosos-text` |
| [`docs/spec/07-phase5-pro-workflows.md`](docs/spec/07-phase5-pro-workflows.md) | **Phase 5:** Offline OCR, PDF/A archival, Compare PDFs, Optimize/Compress, PDF/UA accessibility, batch actions |
| [`docs/spec/08-verification-and-tdd.md`](docs/spec/08-verification-and-tdd.md) | TDD methodology, golden PNGs, adversarial PDF corpus, fuzzing, logging/tracing, CI gates |

---

## License

Wathaeq code is distributed under [MPL-2.0](LICENSE). All crate dependencies are enforced by [`deny.toml`](deny.toml) to be MPL-2.0 or permissive (MIT, Apache-2.0, BSD, Zlib, ISC, Unicode-3.0, OFL)—zero GPL or AGPL dependencies.

Slint is used under its royalty-free license (`LicenseRef-Slint-Royalty-free-2.0`). The standalone viewer includes the `AboutSlint` widget in its About dialog; applications embedding `wathaeq-slint` must meet [Slint's license terms](https://slint.dev/pricing.html).

The viewer's toolbar buttons and states are icons with tooltips from Maktab-Kit 0.2.0 (`IconButton`, `StateIcon`). A host that embeds `WathaeqViewer` compiles it with Maktab-Kit v0.2.0 as its `maktab-kit` library and places one `TooltipLayer { width: 100%; height: 100%; }` last in its window, so the tooltips show; the standalone window already does. The kit's controls need no desktop backend.

## Printing

Press **Ctrl+P** (macOS **⌘P**) or choose **Print** in the toolbar. The preview shows the sheets as they will come out. Choose the printer, copies, pages, paper, orientation, size, both sides and color. Put 2, 4, 6, 9 or 16 pages on a side, or fold a booklet. A booklet of an Arabic document is bound on the right; for a scan without text, choose the reading order yourself. For a booklet on a printer that prints one side, print the front sides, put the paper back, and print the back sides. **Save as PDF** writes the same sheets with text that can still be selected and searched. Changes that are not saved yet are printed too. A document whose author does not allow printing is not printed.

اضغط **Ctrl+P** (macOS **⌘P**) أو اختر **طباعة** من شريط الأدوات. تعرض المعاينة الأوراق كما ستخرج من الطابعة. اختر الطابعة وعدد النسخ والصفحات والورق والاتجاه والحجم والوجهين واللون. يمكنك وضع صفحتين أو 4 أو 6 أو 9 أو 16 صفحة على الوجه الواحد، أو طباعة كتيّب يُجلَّد من اليمين إذا كان المستند عربيًا. وإن كان المستند صورًا ممسوحة بلا نص، فاختر اتجاه القراءة بنفسك. وإن كانت طابعتك تطبع على وجه واحد، فاطبع الأوجه الأمامية ثم أعد الورق واطبع الأوجه الخلفية. يحفظ **حفظ بصيغة PDF** الأوراق نفسها بنص قابل للتحديد والبحث. وتُطبع أيضًا التغييرات التي لم تُحفظ بعد. ولا يُطبع مستند لا يسمح صاحبه بطباعته.

## Opening files from the desktop

Double-click a PDF to open it in the running window. Opening the same file again selects its tab and keeps your edits. Press **Ctrl+K** and choose **Open files in separate windows** or **Open files in new tabs**. The choice is remembered. You can also change it in **All open files** when several tabs are open.

انقر مرتين على ملف PDF لفتحه في النافذة الحالية. إذا كان الملف مفتوحًا، يظهر في علامة تبويبه مع الاحتفاظ بتعديلاتك. اضغط **Ctrl+K** واختر **فتح الملفات في نوافذ منفصلة** أو **فتح الملفات في علامات تبويب جديدة**. يحفظ التطبيق اختيارك. يمكنك أيضًا تغييره من قائمة **كل الملفات المفتوحة** عند فتح عدة علامات تبويب.

## Page view and shortcuts

In dark mode, pages open on a dark gray page. For the original colors, press **Ctrl+Shift+9** (macOS **⌘⇧9**) or choose **White page** in the title toolbar. Open the adjacent **Page view** arrow to choose Graphite, Slate or Warm charcoal. The app remembers the last choice. Press **Ctrl+K** to find the same commands by name.

في المظهر الداكن، تُعرض الصفحات على خلفية رمادية داكنة. اضغط **Ctrl+Shift+9** (macOS **⌘⇧9**) للتبديل بين **صفحة داكنة** و**صفحة بيضاء**. افتح قائمة **عرض الصفحة** لاختيار رمادي أو أزرق رمادي أو بنّي دافئ. يحفظ التطبيق اختيارك. لا تتغيّر ألوان المستند عند الحفظ أو الطباعة.

Text and vector charts use the selected palette. Scans, photo-heavy pages and pages with their own background keep their original appearance unless you choose **Apply to all pages**. Some pages stay white even with this option, including pages with gradients, transparency, complex patterns or too much content whose colors cannot be identified reliably.

تبقى بعض الصفحات بيضاء، مثل الصفحات التي تحتوي على تدرجات لونية أو شفافية أو عناصر يصعب تحديد ألوانها بدقة.

لشمول الصفحات المصوّرة والرسومات، اختر **تطبيق على كل الصفحات**.
