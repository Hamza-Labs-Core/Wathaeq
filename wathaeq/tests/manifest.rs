// SPDX-License-Identifier: MPL-2.0
//! Architectural guardrail tests for the Wathaeq workspace.

use std::path::Path;

#[test]
fn wathaeq_slint_stays_embeddable_without_forcing_winit() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let slint_manifest = std::fs::read_to_string(root.join("wathaeq-slint/Cargo.toml")).unwrap();
    assert!(
        !slint_manifest.contains("backend-winit"),
        "wathaeq-slint must not force backend-winit so Bareed Desktop & Mobile can embed it"
    );
}

#[test]
fn memory_safety_and_license_guardrails_hold() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();

    for rel in [
        "wathaeq-core/src/lib.rs",
        "wathaeq-render/src/lib.rs",
        "wathaeq/src/main.rs",
    ] {
        let src = std::fs::read_to_string(root.join(rel)).unwrap();
        assert!(
            src.contains("#![forbid(unsafe_code)]"),
            "{rel} must forbid unsafe_code"
        );
    }

    let slint_lib = std::fs::read_to_string(root.join("wathaeq-slint/src/lib.rs")).unwrap();
    assert!(
        slint_lib.contains("#![deny(unsafe_code)]"),
        "wathaeq-slint/src/lib.rs must deny unsafe_code"
    );

    let deny = std::fs::read_to_string(root.join("deny.toml")).unwrap();
    assert!(deny.contains("\"MPL-2.0\""), "deny.toml must allow MPL-2.0");
    assert!(
        !deny.contains("\"GPL-3.0") && !deny.contains("\"AGPL-3.0"),
        "deny.toml must never allow GPL/AGPL-only crates"
    );
}

#[test]
fn the_licenses_of_bundled_parts_are_shipped() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let read = |name: &str| {
        let text = std::fs::read_to_string(root.join(name)).unwrap();
        text.replace("\r\n", "\n")
    };
    let notices = read("THIRD-PARTY-NOTICES.txt");
    for part in [
        "Copyright (c) 2020-2026 Pawe\u{142} Kuna",
        "The above copyright notice and this permission notice shall be included",
        "The Alexandria Project Authors",
        "Aref Ruqaa",
        "SIL OPEN FONT LICENSE",
        "PDFium Authors",
    ] {
        assert!(notices.contains(part), "{part}");
    }
    let release = read(".github/workflows/release.yml");
    let files = release.split("extra-files: |\n").nth(1).unwrap();
    let files: Vec<&str> = files.lines().take(2).map(str::trim).collect();
    assert_eq!(files, ["LICENSE", "THIRD-PARTY-NOTICES.txt"]);
}
