// SPDX-License-Identifier: MPL-2.0
//! Page numbers, headers and footers as one setting of the pages they are on.

use crate::error::Result;
use crate::overlay::{expand_overlay_tokens, signature_line, HeaderFooterConfig};
use crate::pages::{EditSession, OverlayLayer};
use crate::writer::PdfBuilder;
use std::collections::HashSet;

fn texts(cfg: &HeaderFooterConfig) -> impl Iterator<Item = &str> {
    [
        &cfg.header_left,
        &cfg.header_center,
        &cfg.header_right,
        &cfg.footer_left,
        &cfg.footer_center,
        &cfg.footer_right,
    ]
    .into_iter()
    .map(|t| t.trim())
    .filter(|t| !t.is_empty())
}

impl EditSession {
    /// Give the pages of `cfg` this header and footer in place of the ones added to them since
    /// the document was opened. Without any text those are only taken away. One step to undo.
    /// Returns whether anything changed; text that cannot be written changes nothing.
    pub fn set_header_footer(&mut self, mut cfg: HeaderFooterConfig) -> Result<bool> {
        self.ensure_base_editable("add page numbers")?;
        // Found out now, because later no page could be shown or saved.
        for text in texts(&cfg) {
            let text = expand_overlay_tokens(text, 1, 1, &cfg.filename, cfg.date_ymd, cfg.rtl);
            let mut scratch = PdfBuilder::new();
            let font = cfg.font_bytes.as_deref();
            signature_line(&mut scratch, &text, font, 1e9, 1e9)?;
        }

        let slots: Vec<u64> = self.current.pages.iter().map(|p| p.slot_id).collect();
        let chosen: Option<Vec<u64>> = cfg.pages.as_ref().map(|pages| {
            let ids = pages.iter().filter_map(|&p| slots.get(p).copied());
            ids.collect()
        });
        let taken: HashSet<u64> = chosen.as_ref().unwrap_or(&slots).iter().copied().collect();

        let mut changed = false;
        let mut layers = Vec::new();
        let mut targets = Vec::new();
        let old = self.current.overlays.iter();
        for (layer, target) in old.zip(&self.current.overlay_slot_targets) {
            let OverlayLayer::HeaderFooter(earlier) = layer else {
                layers.push(layer.clone());
                targets.push(target.clone());
                continue;
            };
            let on = target.as_ref().unwrap_or(&slots);
            if !on.iter().any(|id| taken.contains(id)) && chosen.is_some() {
                layers.push(layer.clone());
                targets.push(target.clone());
                continue;
            }
            changed = true;
            let left: Vec<u64> = on
                .iter()
                .copied()
                .filter(|id| !taken.contains(id))
                .collect();
            if !left.is_empty() {
                let mut earlier = earlier.clone();
                earlier.pages = Some(positions(&slots, &left));
                layers.push(OverlayLayer::HeaderFooter(earlier));
                targets.push(Some(left));
            }
        }
        if texts(&cfg).next().is_some() && !taken.is_empty() {
            changed = true;
            cfg.pages = chosen.as_ref().map(|ids| positions(&slots, ids));
            layers.push(OverlayLayer::HeaderFooter(cfg));
            targets.push(chosen);
        }
        if changed {
            self.push_undo_checkpoint();
            self.current.overlays = layers;
            self.current.overlay_slot_targets = targets;
        }
        Ok(changed)
    }
}

fn positions(slots: &[u64], ids: &[u64]) -> Vec<usize> {
    let wanted: HashSet<&u64> = ids.iter().collect();
    (0..slots.len())
        .filter(|&i| wanted.contains(&slots[i]))
        .collect()
}
