// SPDX-License-Identifier: MPL-2.0
//! Defense-in-depth resource budgets for untrusted PDF attachments and standalone viewing.

/// Resource and safety limits enforced by `wathaeq-core` and `wathaeq-render`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Maximum input PDF byte size.
    pub max_input_bytes: usize,
    /// Maximum number of indirect objects indexed in `xref`.
    pub max_objects: usize,
    /// Maximum number of pages exposed by a document (excess pages truncate cleanly).
    pub max_pages: usize,
    /// Maximum dictionary/outline/object traversal depth.
    pub max_depth: usize,
    /// Maximum total extracted UTF-8 bytes per page.
    pub max_page_text_bytes: usize,
    /// Maximum glyphs extracted per page.
    pub max_page_glyphs: usize,
    /// Maximum output pixels for a single rendered page (`width * height`).
    pub max_render_pixels: usize,
    /// Maximum outline (bookmark) nodes scanned.
    pub max_outline_items: usize,
    /// Maximum annotations inspected per page.
    pub max_page_annotations: usize,
    /// Maximum embedded files inspected per document.
    pub max_embedded_files: usize,
}

impl Limits {
    /// Strict profile for untrusted email attachments (Bareed default).
    pub const fn attachment() -> Self {
        Self {
            max_input_bytes: 64 * 1024 * 1024,
            max_objects: 250_000,
            max_pages: 1_000,
            max_depth: 64,
            max_page_text_bytes: 256 * 1024,
            max_page_glyphs: 64_000,
            max_render_pixels: 16_000_000,
            max_outline_items: 4_096,
            max_page_annotations: 2_048,
            max_embedded_files: 256,
        }
    }

    /// Expanded profile for standalone desktop PDF viewing.
    pub const fn standalone() -> Self {
        Self {
            max_input_bytes: 512 * 1024 * 1024,
            max_objects: 2_000_000,
            max_pages: 20_000,
            max_depth: 128,
            max_page_text_bytes: 2 * 1024 * 1024,
            max_page_glyphs: 250_000,
            max_render_pixels: 32_000_000,
            max_outline_items: 16_384,
            max_page_annotations: 8_192,
            max_embedded_files: 1_024,
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self::attachment()
    }
}
