fn main() {
    println!("cargo::rerun-if-env-changed=CARGO_FEATURE_CEF");
    println!("cargo::rerun-if-env-changed=CEF_PATH");

    let has_cef = std::env::var_os("CARGO_FEATURE_CEF").is_some();
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    if has_cef && target_os == "macos" {
        // Main executable inside `SeltBrowserEngine.app/Contents/MacOS/`
        println!("cargo::rustc-link-arg=-Wl,-rpath,@executable_path/../Frameworks");
        // Helper executables inside `SeltBrowserEngine.app/Contents/Frameworks/<Helper>.app/Contents/MacOS/`
        println!("cargo::rustc-link-arg=-Wl,-rpath,@executable_path/../../../../Frameworks");
    } else if has_cef && target_os == "linux" {
        // Locate bundled `libcef.so` alongside `selt-browser-engine` (e.g. `lib/selt-browser-engine/`).
        println!("cargo::rustc-link-arg=-Wl,-rpath,$ORIGIN");
    }
}
