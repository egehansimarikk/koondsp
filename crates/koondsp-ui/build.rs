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

    #[cfg(windows)]
    // Not when building for another system.
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        windows::add_resources().expect("the icon must fit into the program");
    }
}

/// What the Explorer and the taskbar show.
#[cfg(windows)]
mod windows {
    use std::{env, fs, io, path::Path};

    const ICONS: &str = "../../assets/icons";
    const NAME: &str = "io.github.egehansimarikk.koondsp.png";
    const SIZES: [u32; 3] = [64, 128, 256];

    pub fn add_resources() -> io::Result<()> {
        let directory = env::var("OUT_DIR").map_err(io::Error::other)?;
        let icon = Path::new(&directory).join("koondsp.ico");
        fs::write(&icon, icon_file()?)?;
        let icon = icon.to_str().ok_or(io::ErrorKind::InvalidInput)?;
        winresource::WindowsResource::new()
            .set_icon(icon)
            .set("FileDescription", "Kōon DSP")
            .set("ProductName", "Kōon DSP")
            .set("OriginalFilename", "koondsp.exe")
            .set("LegalCopyright", "GPL-3.0-or-later")
            .compile()
    }

    /// Puts the PNG files together as Windows wants them: a list of contents, then the files.
    fn icon_file() -> io::Result<Vec<u8>> {
        let mut list = vec![0, 0, 1, 0];
        list.extend((SIZES.len() as u16).to_le_bytes());
        let mut offset = list.len() + SIZES.len() * 16;
        let mut files = Vec::new();
        for size in SIZES {
            let path = format!("{ICONS}/{size}x{size}/{NAME}");
            println!("cargo::rerun-if-changed={path}");
            let file = fs::read(path)?;
            // 0 stands for 256. One plane with 32 bits per pixel.
            let side = (size % 256) as u8;
            list.extend([side, side, 0, 0, 1, 0, 32, 0]);
            list.extend((file.len() as u32).to_le_bytes());
            list.extend((offset as u32).to_le_bytes());
            offset += file.len();
            files.extend(file);
        }
        list.extend(files);
        Ok(list)
    }
}
