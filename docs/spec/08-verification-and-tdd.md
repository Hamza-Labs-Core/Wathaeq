# 08 — Verification, TDD, Fuzzing & CI

Wathaeq follows the same strict engineering discipline as `Bareed`, `Nosos`, `Jadawel`, `Shara2e7`, and `Rosoom`: **TDD first, golden rendering tests, adversarial security tests, continuous fuzzing, license enforcement, and cross-OS CI.**

---

## 1. Test-Driven Development (TDD) Policy

- Every parser rule, security budget, text-extraction/BiDi case, rendering behavior, writer operation, redaction guarantee, and UI interaction begins with a failing test before implementation.
- Every bug or review finding gets a permanent regression test (and entry in `docs/regressions.md` for tricky security/fidelity bugs) so bad steps are recorded and never repeated.

---

## 2. Test Layers

### 2.1 Unit & Synthetic PDF Tests (`wathaeq-core/tests/`)
- Synthetic PDFs constructed in-memory by a pure-Rust test builder (zero binary mystery blobs!) covering:
  - Classic `xref` tables, `xref` streams, `/ObjStm`, incremental updates, mild corruption recovery
  - Mixed page sizes, `/CropBox`, `/Rotate` (0/90/180/270)
  - Encrypted PDFs (RC4-40/128, AES-128, AES-256 R5/R6; empty user password vs. user password required vs. wrong password)
  - Logical text extraction: LTR, RTL Arabic, mixed Arabic+English+numbers, Arabic presentation-form normalization, `ToUnicode` CMap edge cases, ligatures
  - Arabic-aware search: tashkeel folding, hamza/alef variants, tatweel stripping, Eastern/Western digits, exact offset round-trip to glyph rects
  - Outline/bookmark trees, embedded files metadata, link classification (`classify_link`)
  - Phases 2–5: round-trip merge/split/rotate/crop, incremental save byte-range preservation, AcroForm filling + appearance synthesis, PAdES signing + self-verification + tamper/shadow-attack detection, true redaction zero-residual verification, PDF/A validation

### 2.2 Adversarial Security Test Suite (`wathaeq-core/tests/security.rs`, `wathaeq-render/tests/adversarial.rs`)
- Zip bombs (high-ratio Flate streams > 200×)
- Recursive Form XObjects & cyclic `/Pages` parent/child loops
- Cyclic `xref` `/Prev` pointers & deeply nested dictionaries/arrays (> 64 levels)
- Oversized images (`> 4,096 × 4,096` px) and excessive drawing-op counts (> 250k ops) verifying `Rendered::partial == true` and bounded RAM/time
- Malicious active content (`/JS`, `/JavaScript`, `/OpenAction`, `/AA`, `/Launch`, `/SubmitForm`, `/GoToR`, `/XFA`, external `/F` streams, `javascript:`/`file:`/`smb:` URIs) verifying 100% neutralization and accurate `SecurityReport`
- Shadow-attack signed PDF fixture verifying post-signature modification detection
- Fake-redaction vs. true-redaction verification (asserting zero leaked strings in raw output bytes AND extracted text)

### 2.3 Golden PNG Rendering Tests (`wathaeq-render/tests/golden.rs`)
Matching `Nosos`:
- Rendered deterministically at `2.0` pixels per point (`144 DPI`).
- Dimensions must match exactly; every pixel is checked independently and no RGBA channel may differ by more than `4` levels.
- Showcase fixtures covering:
  - English business letter / invoice / multi-column report
  - Arabic RTL document (shaping, mixed Latin/digits, borders, tables)
  - Complex vector paths, gradients, transparency, embedded raster images
  - AcroForm fields & annotations (read-only rendering)
  - Dark mode (default white paper + optional night-reading inverted paper)
- Deliberate refresh gated behind `UPDATE_GOLDENS=1` with manual visual inspection.

### 2.4 Slint UI & Accessibility Tests (`wathaeq-slint/tests/`)
- Headless Slint software-renderer tests verifying:
  - Async worker coalescing & stale-scale cancellation
  - Partial-render warning banner & thumbnail rail warning indicator in EN and AR
  - Keyboard navigation (`Ctrl+F`, `Enter`/`Shift+Enter`, `PageUp`/`PageDown`, `Ctrl+C`, `Escape`, Tab order)
  - RTL layout mirroring and panning in Arabic mode
  - `link` callback emission without autonomous navigation

### 2.5 Fuzzing (`fuzz/`)
- `cargo-fuzz` targets:
  - `fuzz_targets/attachment.rs` — runs `wathaeq_core::open` + text extract + first-page `render_checked` under Bareed attachment limits (asserting no panics, no OOM, no infinite loops)
  - `fuzz_targets/writer.rs` (Phase 2+) — round-trip parse → mutate → save → re-parse

---

## 3. Continuous Integration (`.github/workflows/ci.yml`)

Added as soon as the Phase 1 Cargo workspace and `Cargo.lock` land, mirroring `Nosos` and `Jadawel`:
- Matrix: `windows-latest`, `macos-latest`, `ubuntu-latest`
- Gates:
  1. `cargo deny check licenses` (enforcing [`deny.toml`](../../deny.toml): MPL-2.0 + permissive only, zero GPL/AGPL)
  2. `cargo build --release --locked -j 4`
  3. `cargo test --release --locked -j 4`
  4. `cargo clippy --release --locked -j 4 --workspace --all-targets -- -D warnings`
  5. `#![forbid(unsafe_code)]` check across all Wathaeq crates
