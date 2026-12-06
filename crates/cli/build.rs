//! Embed the shared application icon in the Windows executable.

fn main() {
    for path in ["../gui/icons/app.rc", "../gui/icons/icon.ico"] {
        println!("cargo:rerun-if-changed={path}");
    }
    embed_resource::compile(
        "../gui/icons/app.rc",
        embed_resource::ParamsIncludeDirs(["../gui/icons"]),
    )
    .manifest_optional()
    .expect("failed to embed the application icon");
}
