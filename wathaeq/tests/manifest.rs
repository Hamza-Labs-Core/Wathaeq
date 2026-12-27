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
        "Wathaeq Signs",
        // Drawn into the frames of windows on Linux by a library.
        "Copyright (c) 2009-2011, Understanding Limited",
        "SIL OPEN FONT LICENSE",
        "PDFium Authors",
    ] {
        assert!(notices.contains(part), "{part}");
    }

    // Every font file of the app has its license beside it, and all of that text is shipped.
    let flat = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let all = flat(&notices);
    let mut fonts = 0;
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.is_dir() {
                // Fonts for tests are not in the app.
                if !name.starts_with('.') && !["target", "tests", "docs"].contains(&&*name) {
                    folders.push(path);
                }
                continue;
            }
            let end = name.rsplit('.').next().unwrap_or_default().to_lowercase();
            if !["ttf", "otf", "ttc", "pfb", "woff", "woff2"].contains(&&*end) {
                continue;
            }
            fonts += 1;
            let family = name.split(['-', '.']).next().unwrap();
            let license = path.with_file_name(format!("{family}-OFL.txt"));
            let license = std::fs::read_to_string(&license)
                .unwrap_or_else(|e| panic!("{name} has no license, {}: {e}", license.display()));
            assert!(all.contains(&flat(&license)), "the license of {name}");
        }
    }
    assert_eq!(fonts, 3, "Alexandria, Aref Ruqaa and Wathaeq Signs");

    let release = read(".github/workflows/release.yml");
    let files = release.split("extra-files: |\n").nth(1).unwrap();
    let files: Vec<&str> = files.lines().take(2).map(str::trim).collect();
    assert_eq!(files, ["LICENSE", "THIRD-PARTY-NOTICES.txt"]);
}
