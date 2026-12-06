fn main() {
    // `tauri_build::build` embeds `icons/icon.ico` in the Windows executable;
    // `crates/cli` and `crates/web` compile the shared `icons/app.rc` instead.
    #[cfg(feature = "desktop")]
    tauri_build::build();
}
