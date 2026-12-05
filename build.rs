fn main() {
    // Debug builds keep element info so the UI tests can find widgets by
    // their accessible labels; release builds stay lean.
    let debug = std::env::var("PROFILE").as_deref() == Ok("debug");
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent-dark".into())
        .with_debug_info(debug);
    slint_build::compile_with_config("ui/app.slint", config).expect("Slint derlenemedi");

    // Icon for hafif.exe in Explorer and the taskbar. A missing resource
    // compiler only costs the icon, never the build.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        if let Err(e) = res.compile() {
            println!("cargo:warning=exe ikonu eklenemedi: {e}");
        }
    }
}
