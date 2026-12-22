//! Embeds the app icon (resource 1, which GPUI loads for its windows) and version
//! info. `embed-resource` uses rc.exe on Windows and llvm-rc when cross-compiling.

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        if let Err(error) = embed_resource::compile("assets/app.rc", embed_resource::NONE)
            .manifest_optional()
        {
            println!("cargo:warning=could not embed the app icon: {error}");
        }
    }
}
