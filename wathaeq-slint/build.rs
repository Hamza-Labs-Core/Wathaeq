// SPDX-License-Identifier: MPL-2.0
//! Compile the viewer UI with the Maktab-Kit `.slint` library, which the kit's own build script
//! publishes as `DEP_MAKTAB_KIT_UI_DIR`, and embed the user guide for the help window.
fn main() {
    guide_build::embed("../docs/guide");
    let kit = std::env::var_os("DEP_MAKTAB_KIT_UI_DIR").expect("maktab-kit is a dependency");
    // For tests/cashmere.rs.
    println!(
        "cargo:rustc-env=MAKTAB_KIT_UI={}",
        std::path::Path::new(&kit).display()
    );
    let config = slint_build::CompilerConfiguration::new()
        .with_library_paths(std::collections::HashMap::from([(
            "maktab-kit".to_string(),
            kit.into(),
        )]))
        // Element names for the workspace tests, which find title-bar controls by their labels.
        .with_debug_info(std::env::var_os("CARGO_FEATURE_TEST_PROBE").is_some());
    // The title bar alone, for tests/cashmere_states.rs, which finds its parts by name.
    let bar = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("bar_host.rs");
    let inputs = slint_build::compile_with_output_path(
        "tests/bar_host.slint",
        bar,
        config.clone().with_debug_info(true),
    )
    .expect("compile the title bar for its test");
    for input in inputs {
        println!("cargo:rerun-if-changed={}", input.display());
    }
    slint_build::compile_with_config("ui/app.slint", config).expect("compile the viewer UI");
}
