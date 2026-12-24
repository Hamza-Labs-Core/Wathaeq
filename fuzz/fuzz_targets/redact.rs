// SPDX-License-Identifier: MPL-2.0
//! Files and marks at random. Nothing that is marked wherever it is seen may be in the new file.
#![no_main]
#[path = "../../wathaeq-core/tests/random_marks/mod.rs"]
mod random_marks;

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let _ = random_marks::check(data);
});
