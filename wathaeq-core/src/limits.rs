// SPDX-License-Identifier: MPL-2.0
//! Defense-in-depth resource budgets for untrusted PDF attachments and standalone viewing.

/// Resource and safety limits enforced by `wathaeq-core` and `wathaeq-render`.
///
/// Hosts may customize budgets via `Limits::attachment()` or `Limits::standalone()`,
/// and `Limits::clamped()` enforces hard safety ceilings so misconfigured callers
/// cannot bypass core DoS defenses.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits {
    /// Maximum input PDF byte size.
    pub max_input_bytes: usize,
    /// Maximum number of indirect objects indexed in `xref`.
    pub max_objects: usize,
    /// Maximum number of pages exposed by a document (excess pages truncate cleanly).
    pub max_pages: usize,
    /// Maximum dictionary/outline/object traversal depth.
    pub max_depth: usize,
    /// Maximum decompressed bytes permitted for a single stream.
    pub max_stream_bytes: usize,
    /// Maximum decompressed-to-compressed expansion ratio permitted for a single stream.
    pub max_stream_expansion_ratio: usize,
    /// Maximum cumulative decompressed bytes across stream inspection.
    pub max_total_decompressed_bytes: usize,
    /// Maximum decoded image pixel count (`width * height`).
    pub max_image_pixels: usize,
    /// Maximum content-stream drawing/text operations inspected per page.
    pub max_ops_per_page: usize,
    /// Maximum total extracted UTF-8 bytes per page.
    pub max_page_text_bytes: usize,
    /// Maximum glyphs extracted per page.
    pub max_page_glyphs: usize,
    /// Maximum Form XObject nesting depth.
    pub max_xobject_depth: usize,
    /// Maximum xref `/Prev` chain depth.
    pub max_xref_prev_depth: usize,
    /// Maximum decoded byte length for a single PDF metadata/UI string.
    pub max_string_bytes: usize,
    /// Maximum marked-content (`BDC`/`BMC`) nesting depth during text extraction.
    pub max_marked_content_depth: usize,
    /// Maximum single page width or height in points (PDF 1.7 spec ceiling = 14,400 pt = 200 in).
    pub max_page_dim_pt: f32,
    /// Maximum output pixels for a single rendered page (`width * height`).
    pub max_render_pixels: usize,
    /// Maximum outline (bookmark) nodes scanned.
    pub max_outline_items: usize,
    /// Maximum annotations inspected per page.
    pub max_page_annotations: usize,
    /// Maximum embedded files inspected per document.
    pub max_embedded_files: usize,
    /// Maximum bytes of the copies that pages with refused pictures are drawn from, all pages of a
    /// document together. One page gets half of it at most.
    pub max_stand_in_bytes: usize,
}

/// A page that is laid on a sheet gets some commands around it: a few for its place, four for
/// each comment ([`Limits::max_page_annotations`]), and a `Q` for each `q` that it leaves open.
/// One that is within the limit by itself has to be within it there, too.
pub(crate) const PLACING_OPS: usize = 100_000;

impl Limits {
    /// These, for one page that was within them and is on a sheet of its own now.
    pub(crate) fn for_placed_page(self) -> Self {
        Self {
            max_ops_per_page: self.max_ops_per_page.saturating_add(PLACING_OPS),
            ..self
        }
    }

    /// Strict profile for untrusted email attachments (Bareed default).
    pub const fn attachment() -> Self {
        Self {
            max_input_bytes: 64 * 1024 * 1024,
            max_objects: 250_000,
            max_pages: 1_000,
            max_depth: 64,
            max_stream_bytes: 32 * 1024 * 1024,
            max_stream_expansion_ratio: 100,
            max_total_decompressed_bytes: 128 * 1024 * 1024,
            max_image_pixels: 40_000_000,
            max_ops_per_page: 250_000,
            max_page_text_bytes: 256 * 1024,
            max_page_glyphs: 64_000,
            max_xobject_depth: 16,
            max_xref_prev_depth: 16,
            max_string_bytes: 4 * 1024,
            max_marked_content_depth: 64,
            max_page_dim_pt: 14_400.0,
            max_render_pixels: 16_000_000,
            max_outline_items: 4_096,
            max_page_annotations: 2_048,
            max_embedded_files: 256,
            max_stand_in_bytes: 256 * 1024 * 1024,
        }
    }

    /// Expanded profile for standalone desktop PDF viewing (also the hard ceiling).
    pub const fn standalone() -> Self {
        Self {
            max_input_bytes: 512 * 1024 * 1024,
            max_objects: 2_000_000,
            max_pages: 20_000,
            max_depth: 128,
            max_stream_bytes: 128 * 1024 * 1024,
            max_stream_expansion_ratio: 200,
            max_total_decompressed_bytes: 512 * 1024 * 1024,
            // A3 at 600 dpi and A1 at 300 dpi have less than 70 million.
            max_image_pixels: 72_000_000,
            max_ops_per_page: 1_000_000,
            max_page_text_bytes: 2 * 1024 * 1024,
            max_page_glyphs: 250_000,
            max_xobject_depth: 32,
            max_xref_prev_depth: 64,
            max_string_bytes: 16 * 1024,
            max_marked_content_depth: 128,
            max_page_dim_pt: 32_768.0,
            max_render_pixels: 32_000_000,
            max_outline_items: 16_384,
            max_page_annotations: 8_192,
            max_embedded_files: 1_024,
            max_stand_in_bytes: 256 * 1024 * 1024,
        }
    }

    /// Clamp every limit into `[1, standalone_ceiling]` so untrusted callers cannot disable caps.
    pub fn clamped(self) -> Self {
        let cap = Self::standalone();
        let dim = if self.max_page_dim_pt.is_finite() {
            self.max_page_dim_pt.clamp(72.0, cap.max_page_dim_pt)
        } else {
            cap.max_page_dim_pt
        };
        Self {
            max_input_bytes: self.max_input_bytes.clamp(1, cap.max_input_bytes),
            max_objects: self.max_objects.clamp(1, cap.max_objects),
            max_pages: self.max_pages.clamp(1, cap.max_pages),
            max_depth: self.max_depth.clamp(1, cap.max_depth),
            max_stream_bytes: self.max_stream_bytes.clamp(1, cap.max_stream_bytes),
            max_stream_expansion_ratio: self
                .max_stream_expansion_ratio
                .clamp(1, cap.max_stream_expansion_ratio),
            max_total_decompressed_bytes: self
                .max_total_decompressed_bytes
                .clamp(1, cap.max_total_decompressed_bytes),
            max_image_pixels: self.max_image_pixels.clamp(1, cap.max_image_pixels),
            // With what laying a page on a sheet adds: see `for_placed_page`.
            max_ops_per_page: self
                .max_ops_per_page
                .clamp(1, cap.max_ops_per_page + PLACING_OPS),
            max_page_text_bytes: self.max_page_text_bytes.clamp(1, cap.max_page_text_bytes),
            max_page_glyphs: self.max_page_glyphs.clamp(1, cap.max_page_glyphs),
            max_xobject_depth: self.max_xobject_depth.clamp(1, cap.max_xobject_depth),
            max_xref_prev_depth: self.max_xref_prev_depth.clamp(1, cap.max_xref_prev_depth),
            max_string_bytes: self.max_string_bytes.clamp(1, cap.max_string_bytes),
            max_marked_content_depth: self
                .max_marked_content_depth
                .clamp(1, cap.max_marked_content_depth),
            max_page_dim_pt: dim,
            max_render_pixels: self.max_render_pixels.clamp(1, cap.max_render_pixels),
            max_outline_items: self.max_outline_items.clamp(1, cap.max_outline_items),
            max_page_annotations: self.max_page_annotations.clamp(1, cap.max_page_annotations),
            max_embedded_files: self.max_embedded_files.clamp(1, cap.max_embedded_files),
            max_stand_in_bytes: self.max_stand_in_bytes.clamp(1, cap.max_stand_in_bytes),
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self::attachment()
    }
}
