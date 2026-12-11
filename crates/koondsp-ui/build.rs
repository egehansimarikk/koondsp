// SPDX-License-Identifier: GPL-3.0-or-later

fn main() {
    // Element information lets tests find widgets by their label. Release builds go without it.
    let is_debug = std::env::var("PROFILE").is_ok_and(|p| p == "debug");
    let config = slint_build::CompilerConfiguration::new()
        .with_style("material".into())
        .with_default_translation_context(slint_build::DefaultTranslationContext::None)
        .with_bundled_translations("lang")
        .with_debug_info(is_debug);
    slint_build::compile_with_config("ui/app.slint", config).expect("the UI must compile");
}
