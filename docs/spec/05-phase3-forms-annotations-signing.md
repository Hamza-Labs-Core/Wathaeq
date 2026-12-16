# 05 — Phase 3: Forms, Annotations & Cryptographic Signing

**Milestone Goal:** Deliver complete **AcroForm** filling & authoring, full PDF **annotation/markup**, and legally valid **PAdES cryptographic digital signatures** with AES-256 encryption—all using pure Rust, incremental saves, and zero JavaScript execution.

---

## 1. Interactive Form Filling & AcroForm Authoring

### 1.1 Form Filling (All Standard AcroForm Field Types)
- **Text fields (`/FT /Tx`):** Single-line, multiline, password masking, max-length (`/MaxLen`), comb fields (fixed-character boxes), alignment (left/center/right + auto-RTL Arabic detection), rich text (`/RV`), and clean appearance-stream (`/AP /N`) synthesis via `nosos-text` so filled forms look identical in every PDF viewer (including Arabic/RTL text!).
- **Checkboxes (`/FT /Btn`):** Proper `/V` and `/AS` on/off state toggling with matching ZapfDingbats / vector checkmarks, crosses, circles, and squares.
- **Radio button groups (`/FT /Btn` with Radio flag):** Mutually exclusive group selection, kids-array handling, and `/Off` deselection where allowed.
- **Dropdowns & List boxes (`/FT /Ch`):** Combo boxes (with editable custom value support), scrollable multi-select list boxes, display-value vs. export-value (`/Opt` pairs).
- **Signature fields (`/FT /Sig`):** Click to sign (see Section 3).
- **Safe Declarative Calculations & Formatting (Zero Arbitrary JS):**
  - Support standard PDF field formatting (number, percentage, currency, date, zip/phone/custom masks) and common Acrobat built-in calculations (`AFSimple_Calculate` `SUM`/`PRD`/`AVG`/`MIN`/`MAX`, `AFPercent_Format`, `AFNumber_Format`, `AFDate_Format`) via a **strict, safe declarative parser**—recognizing only the fixed allowlist of standard Acrobat calculation patterns without ever instantiating a JavaScript VM!
  - Unknown arbitrary `/JS` scripts remain neutralized with a clear, non-intrusive notice.
- **Form Data Import / Export:** Import and export FDF, XFDF, and JSON field maps; "Reset Form" and "Flatten Form" (bake `/AP` streams into page content and remove interactive widgets).

### 1.2 Form Author / Designer Mode
- Drag-and-drop creation, resize, align/distribute, snap-to-grid, and tab-order editing for all AcroForm field types.
- Auto-detect fields heuristic (detect horizontal lines, bordered boxes, and checkbox squares on static/scanned PDFs to suggest form fields).
- Field properties inspector: name (including hierarchical dot notation `buyer.address.city`), tooltip (`/TU`), required/read-only/hidden flags, font/size/color, default value, validation pattern, and declarative calculation formula.

---

## 2. Full PDF Annotation & Markup Suite

Every annotation writes spec-compliant `/Annots` dictionaries + crisp `/AP` appearance streams (so annotations render identically in Acrobat, Preview, Chrome, and Bareed):

- **Text Markup:** Highlight, Underline, Strikeout, Squiggly underline (snapped to exact glyph quad-points `/QuadPoints`, supporting LTR, RTL Arabic, and wrapped multi-line selections).
- **Comments & Sticky Notes:** Popup `/Text` notes, threaded replies (`/IRT` In-Reply-To), author, timestamp, review status (`Accepted`, `Rejected`, `Cancelled`, `Completed`, `None`), filterable Comments Sidebar with search and export to summary PDF/Markdown.
- **Drawing & Shapes:** Freehand Ink (`/Ink` with smooth Bézier fitting & pressure/width options), Line, Arrow, Rectangle, Ellipse, Polygon, Polyline, Cloud border, and Callout text box (`/FreeText` with leader line).
- **Typewriter / Add Text:** Borderless `/FreeText` box with full EN/AR shaping via `nosos-text`, font/size/color picker, and optional flatten.
- **Stamps:** Standard built-in bilingual stamps (`Approved` / `معتمد`, `Confidential` / `سري`, `Draft` / `مسودة`, `Final` / `نهائي`, `Void` / `ملغى`), dynamic stamps (auto user name + Gregorian/Hijri date), and custom image/PDF stamps.
- **Measurement Tools:** Calibrated scale ruler (distance, perimeter, area) storing standard PDF `/Measure` dictionaries.
- **Attachment & Link Annotations:** Add/edit internal page links, external URLs (validated by `classify_link`), and file attachments.

---

## 3. Signatures: Handwritten & Cryptographic PAdES

### 3.1 Visual / Handwritten Signatures
- Create, save (locally encrypted), and place signatures via mouse/trackpad/stylus ink, typed signature font, or transparent image upload (with auto background removal).
- Reusable initials and date stamps.

### 3.2 Cryptographic Digital Signatures (PAdES / ISO 32000-2)
- **Standards:** PAdES-B-B, PAdES-B-T (RFC 3161 trusted timestamping via optional user-initiated TSA), PAdES-B-LT / B-LTA (Long-Term Validation embedding OCSP/CRL revocation info into `/DSS` Document Security Store + Document Time-Stamp).
- **Key Sources:** PKCS#12 / `.pfx` files, OS certificate stores (Windows CNG / CryptoAPI, macOS Keychain, Linux PKCS#11 smart cards / hardware tokens like YubiKey).
- **Algorithms:** Pure-Rust RSA-PSS / RSA-PKCS#1 v1.5 (SHA-256/384/512) and ECDSA (P-256 / P-384) via RustCrypto (`cms`, `x509-cert`, `rsa`, `p256`, `p384`, `sha2`).
- **Incremental Save Guarantee:** Signing ALWAYS appends an incremental update with exact `/ByteRange` calculation so multiple co-signers can sign sequentially without breaking earlier signatures!
- **Certification & Approval Signatures:** Support DocMDP (`/P` 1 = no changes, 2 = fill forms & sign, 3 = fill forms, annotate & sign).
- **Signature Verification Panel (Expanded from Phase 1):** Full X.509 chain verification against OS/custom trust anchors, CRL/OCSP status (opt-in network check only when user clicks Verify), revision viewer ("View Signed Version"), and shadow-attack detection highlighting any object modified after the signature's `/ByteRange`.

---

## 4. Password Encryption & Permissions

- Encrypt PDFs with **AES-256 (PDF 2.0 / ISO 32000-2 Algorithm 2.A / R=6)** using pure-Rust RustCrypto primitives.
- Separate **Open (User) Password** and **Permissions (Owner) Password** (print, copy, modify, annotate, assemble permissions).
- Remove encryption cleanly when authorized.
- Warn clearly when opening legacy weak RC4-40/RC4-128 PDFs and offer one-click upgrade to AES-256.
