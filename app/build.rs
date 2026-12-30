fn main() {
    slint_build::compile("ui/app.slint").expect("ui/app.slint");

    // build.bat sets this when credentials.json sits next to it: the OAuth client is then built into
    // the exe (like the Python build). Only for your own copy: never share such an exe or setup.exe.
    println!("cargo::rustc-check-cfg=cfg(bundled_credentials)");
    println!("cargo:rerun-if-env-changed=CLASSROOM_SYNC_BUNDLE");
    if let Ok(p) = std::env::var("CLASSROOM_SYNC_BUNDLE")
        && std::path::Path::new(&p).is_file()
    {
        println!("cargo:rerun-if-changed={p}");
        println!("cargo:rustc-cfg=bundled_credentials");
        println!("cargo:rustc-env=CLASSROOM_SYNC_BUNDLE={p}");
    }

    // exe icon (Explorer, taskbar, Start menu) and version info, read by the installer
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=../app.ico");
        winresource::WindowsResource::new()
            .set_icon("../app.ico")
            .set("FileDescription", "Classroom Sync")
            .set("ProductName", "Classroom Sync")
            .compile()
            .expect("embedding app.ico (needs the Windows SDK's rc.exe)");
    }
}
