// SPDX-License-Identifier: MPL-2.0
//! Prints what Wathaeq reads from PDFs, for compare.py. Copied into the
//! examples folder of both versions, so it uses only their public API.
//!   text <list>: every page, and the hits of each phrase in <file>.q
//!   time <file>...: pages and milliseconds to read them
use std::io::Write;
use wathaeq_core::{Document, Limits};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let open = |file: &str| {
        // compare.py shows the last one when something goes wrong.
        eprintln!("reading {file}");
        Document::open(std::fs::read(file).unwrap(), Limits::attachment()).unwrap()
    };
    if args[1] == "text" {
        for file in std::fs::read_to_string(&args[2]).unwrap().lines() {
            let doc = open(file);
            for page in 0..doc.page_count() {
                let text = doc.page_text(page).unwrap();
                let mut last = 0;
                for glyph in &text.glyphs {
                    assert!(
                        glyph.byte_start >= last && glyph.byte_end <= text.text.len(),
                        "{file}"
                    );
                    last = glyph.byte_end;
                }
                assert!(!text.truncated, "{file}");
                for line in text.text.lines() {
                    writeln!(out, "L\t{file}\t{line}").unwrap();
                }
            }
            for phrase in std::fs::read_to_string(format!("{file}.q"))
                .unwrap()
                .lines()
            {
                writeln!(out, "Q\t{file}\t{phrase}\t{}", doc.search(phrase).len()).unwrap();
            }
        }
    } else {
        for file in &args[2..] {
            let doc = open(file);
            let start = std::time::Instant::now();
            for page in 0..doc.page_count() {
                doc.page_text(page).unwrap();
            }
            let ms = start.elapsed().as_secs_f64() * 1000.0;
            writeln!(out, "{file}\t{}\t{ms:.4}", doc.page_count()).unwrap();
        }
    }
}
