fn main() {
    #[cfg(target_os = "macos")]
    {
        println!("cargo:rerun-if-changed=src/macos/bridge.m");
        cc::Build::new()
            .file("src/macos/bridge.m")
            .flag("-fobjc-arc")
            .flag("-Wno-deprecated-declarations")
            .compile("selt_desktop_macos_bridge");

        for fw in [
            "ApplicationServices",
            "AppKit",
            "Carbon",
            "CoreFoundation",
            "CoreGraphics",
            "CoreMedia",
            "CoreVideo",
            "Foundation",
            "IOKit",
            "ScreenCaptureKit",
            "Vision",
        ] {
            println!("cargo:rustc-link-lib=framework={fw}");
        }
    }
}
