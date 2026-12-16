// SPDX-License-Identifier: MPL-2.0
#![no_main]

use libfuzzer_sys::fuzz_target;
use std::sync::atomic::AtomicBool;
use wathaeq_core::{Document, Limits};
use wathaeq_render::{render_checked, RenderOptions};

fuzz_target!(|data: &[u8]| {
    let limits = Limits::attachment();
    let Ok(doc) = Document::open(data.to_vec(), limits) else {
        return;
    };
    let _ = doc.security_report();
    let _ = doc.outline();
    let _ = doc.embedded_files();
    if doc.page_count() > 0 {
        let _ = doc.page_text(0);
        let _ = doc.page_links(0);
        let cancel = AtomicBool::new(false);
        let _ = render_checked(&doc, 0, 1.0, RenderOptions::default(), &cancel);
    }
});
