# 02 — Security Model & Resource Budgets

Untrusted PDF email attachments (opened inside **Bareed**) and untrusted internet downloads are **first-class adversarial inputs**. Wathaeq eliminates entire classes of Acrobat vulnerabilities by design rather than patching them reactively.

---

## 1. Threat Model & Active-Content Policy

| Attack Vector | Acrobat Historical Risk | Wathaeq Policy |
| --- | --- | --- |
| **Embedded JavaScript (`/JS`, `/JavaScript`, `/AA`, `/OpenAction`)** | Arbitrary code execution, sandbox escapes, phishing popups | **Hard disabled.** Never parsed as code, never executed. Presence is recorded in `Document::security_report` so the UI/host can notify the user. |
| **Dynamic XFA Forms (`/XFA`)** | XML/JS engine exploits, external schema fetches | **No XFA scripting or dynamic layout.** Static fallback AcroForm/page appearance is displayed read-only; if XFA-only without static fallback, display a clear bilingual notice. |
| **Launch / System Actions (`/Launch`, `/ImportData`, `/ResetForm`, `/SubmitForm`, `/GoToR`, `/GoToE`, `/Sound`, `/Movie`, `/RichMedia`, `/3D`)** | Running local executables, exfiltrating NTLM/SMB hashes or form data | **Blocked by default.** Never executed automatically. Any user-clicked external action is downgraded to an inert inspection dialog or rejected outright. |
| **External Streams & Remote References (`/F`, `/EF` external, `/URI`, OPI, external XObjects)** | Silent tracking pixels, SSRF, NTLM credential leak (`\\attacker\share`) | **Zero network or filesystem I/O during open/render.** External streams are ignored and reported. Clicking `/URI` emits `LinkTarget` to the host after `classify_link()`; `file://`, `smb://`, `javascript:`, `data:` are blocked. |
| **C/C++ Parser & Image Codec Bugs (JBIG2, JPEG2000, CCITT, Type1/CFF)** | Zero-click memory corruption (e.g., FORCEDENTRY) | **100% pure Rust (`#![forbid(unsafe_code)]`)** across parser, object graph, image decoders (`hayro-jbig2`, `hayro-jpeg2000`, `hayro-ccitt`), and rasterizer. |
| **Decompression / Zip Bombs & Recursive XObjects** | OOM crash / CPU freeze on 50 KB malicious PDF | **Strict multi-layered budgets** (Section 2) + cooperative cancellation (`&AtomicBool`). **Phase 1 encrypted `/ObjStm` policy:** encrypted PDFs containing compressed object streams fail closed with `Error::EncryptionUnsupported` prior to open so an encrypted `/ObjStm` decompression bomb cannot bypass pre-open bounded decompression (bounded post-decryption `/ObjStm` support is tracked for Phase 2). |
| **Fake Redaction (Black Rectangle Overlay)** | Sensitive text/metadata leaked underneath black boxes | **True destructive redaction (Phase 4)** physically strips intersecting glyphs, paths, and image pixels + verifies zero remaining text in the redacted region. |
| **Shadow Attacks on Signed PDFs** | Attacker appends an incremental update hiding/altering signed content while signature still shows "valid" | **Revision-aware signature verification** inspects every byte range, flags post-signature incremental modifications, and lets users view the exact signed revision. |

---

## 2. Concrete Resource Budgets (Attachment Profile vs. Standalone Profile)

Every untrusted document passes through `wathaeq_core::Limits`. Two default profiles exist (hosts may customize within hard ceilings):

| Limit | Bareed Attachment Profile | Standalone Desktop Profile | Behavior on Breach |
| --- | --- | --- | --- |
| **Input PDF size** | `64 MiB` | `512 MiB` (streamed/mmap'd) | Typed `Error::InputTooLarge` |
| **Total indirect objects** | `250,000` | `2,000,000` | Reject or stop scan with `truncated = true` |
| **Max pages** | `1,000` | `20,000` | Truncate cleanly with bilingual notice |
| **Xref / trailer chain depth** | `16` | `64` | Reject cycle/excessive chain |
| **Object / dictionary / array nesting depth** | `64` | `128` | Reject malformed deep nesting |
| **XObject / Form recursion depth** | `16` | `32` | Stop recursion, mark `Rendered::partial = true` |
| **Single stream decompressed size** | `32 MiB` | `128 MiB` | Reject stream, set `partial = true`. A picture may be larger: as many bytes as its width, height and depth need, up to `4` bytes for each pixel of the image limit below (`160 MB` / `288 MB`), and always within the total for its page |
| **Stream expansion ratio** | `100×` (above `128 KiB` floor) | `200×` (above `128 KiB` floor) | Reject zip-bomb stream. The floor is the full size of the letter table of a font (`/CIDToGIDMap`, `131,072` bytes), which is nearly all zeros in many files. The ratio does not limit what the pixels of a picture need, since a blank scan packs about `1000×` |
| **Total decompressed stream budget (open)** | `128 MiB` | `512 MiB` | Evict/bound memory |
| **Single decoded image dimensions** | `40,000,000` px (covers 600-DPI A4/Letter scans) | `72,000,000` px (covers 600-DPI A3 and 300-DPI A1 scans) | Reject oversized reachable image + `Rendered::partial = true` |
| **Rendered page/tile pixel cap** | `16,000,000` px | `32,000,000` px | Cap/tile scale |
| **Drawing ops per page** | `250,000` ops / `64,000` glyphs | `1,000,000` ops / `250,000` glyphs | Stop drawing page, set `Rendered::partial = true` |
| **Text extraction per page** | `256 KiB` UTF-8 | `2 MiB` UTF-8 | Truncate page text cleanly, flag `truncated` |
| **Font parsing / embedded fonts** | Never register attachment fonts into OS/process global font cache; per-document scoped & memory-capped (`32 MiB`) | Same — strictly document-scoped | Fallback to bundled OFL fonts |

### Black-out refuses instead of skipping
Rendering may leave out what is over a limit and say so. Black-out may not: a part that nobody could read would stay in the new file while the person believes that it is gone. So before anything is removed, `redact/bounds.rs` walks everything that can be reached from the catalog. It returns `RedactError::TooLarge`, and no file is written, when
- a stream that black-out reads is over the stream, ratio or total limits above, whatever the stream says that it is. Only what is named as a picture and also says so follows the rules for pictures. Attached files, XML metadata and private data of other apps are not read.
- a stream says that its content is in another file, or has a filter that cannot be resolved.
- one page has more content than the limit of a stream, or all pages or all streams together have more than the total limit plus `20×` the size of the file.
- a page or drawing has more letters than the limit of drawing ops, or more than `8×` as many values.

This is measured on the copy that black-out writes first and then works on, not on the original. That copy has only what the pages use from their lists, so an unused drawing or font is neither read nor in the new file, however large it is. When the content of a page cannot be read, all of its lists are copied and measured.

Every later read has the same limits, and a page that is over them then is refused as unreadable.

### Partial-Render Transparency (`Rendered::partial`)
Matching `Nosos`:
- Whenever a page hits an image, XObject-recursion, or drawing-op budget, rendering **never silently pretends the page is complete**.
- `wathaeq_render::render_checked` returns `Rendered { pixmap, partial: true, reasons }`.
- `WathaeqViewer` displays a non-dismissible bilingual warning banner whenever a partial page is in view:
  - EN: `"Part of a page in view couldn't be shown"`
  - AR: `"تعذّر عرض جزء من إحدى الصفحات الظاهرة"`
- The thumbnail rail marks affected pages with a warning indicator and screen-reader description.

---

## 3. Security Inspection Report (`Document::security_report`)

On open, `wathaeq-core` records a structured `SecurityReport` without executing any active feature:
- `has_javascript: bool` (count of `/JS` / `/JavaScript` / `/AA` / `/OpenAction` scripts neutralized)
- `has_xfa: bool` (dynamic XFA detected & neutralized)
- `blocked_actions: Vec<BlockedActionKind>` (`/Launch`, `/SubmitForm`, `/ImportData`, `/GoToR`, external streams)
- `encryption: EncryptionStatus` (None, RC4-40/128 [warn weak], AES-128, AES-256, Permissions flags)
- `signatures: Vec<SignatureSummary>` (valid, invalid, untrusted-root, modified-after-signing / shadow-attack warning)
- `embedded_files: Vec<EmbeddedFileInfo>` (name, MIME, size — read-only metadata; never auto-extracted or executed; warns on executable extensions)
- `external_links: usize`

---

## 4. Untrusted Link Classification (`classify_link`)

Every link annotation (`/Subtype /Link`) is classified before exposure to the host or UI:
- **Internal destinations** (`/GoTo` page/XYZ/Fit): validated against `0..page_count`, executed inside the viewer.
- **External URIs** (`/URI`): parsed strictly; `http://`, `https://`, `mailto:` are tagged with normalized host/display info (detecting punycode/IDN homographs and mismatched visible anchor text vs. target URI—matching Bareed's anti-phishing rules). Dangerous schemes (`javascript:`, `file:`, `smb:`, `cmd:`, `ms-msdt:`, `data:`) are rejected outright.
- **No automatic navigation:** Links activate only on explicit user click or keyboard Enter while focused.

---

## 5. Process Isolation Guidance for Hosts

While pure-Rust `#![forbid(unsafe_code)]` + strict budgets eliminate memory corruption and runaway allocations, hosts embedding Wathaeq for untrusted email attachments (**Bareed**) should still execute `wathaeq_core::open` and `wathaeq_render::render_checked` on a dedicated worker thread (and optionally a sandboxed worker subprocess with OS memory/CPU job limits) with wall-clock timeouts.
