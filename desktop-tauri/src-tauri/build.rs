fn main() {
    // Cargo caches the generated Windows resource, so icon edits alone do not trigger a
    // rebuild and the executable keeps its previous icon. Track the icon files explicitly.
    for icon in ["icons/icon.ico", "icons/icon.png", "icons/32x32.png", "icons/128x128.png"] {
        println!("cargo:rerun-if-changed={icon}");
    }
    // tauri-build embeds the Common-Controls v6 dependency only into bin targets, so test
    // harnesses load comctl32 v5 and fail with STATUS_ENTRYPOINT_NOT_FOUND on TaskDialogIndirect.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let arch = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
            Ok("x86_64") => "amd64",
            Ok("aarch64") => "arm64",
            _ => "x86",
        };
        println!(
            "cargo:rustc-link-arg=/MANIFESTDEPENDENCY:type='win32' \
             name='Microsoft.Windows.Common-Controls' version='6.0.0.0' \
             processorArchitecture='{arch}' publicKeyToken='6595b64144ccf1df' language='*'"
        );
    }
    tauri_build::build()
}
