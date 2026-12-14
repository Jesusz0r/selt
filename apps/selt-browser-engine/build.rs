fn main() {
    println!("cargo::rerun-if-env-changed=CARGO_FEATURE_CEF");
    println!("cargo::rerun-if-env-changed=CEF_PATH");

    let has_cef = std::env::var_os("CARGO_FEATURE_CEF").is_some();
    let is_macos = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos");

    if has_cef && is_macos {
        // Main executable inside `SeltBrowserEngine.app/Contents/MacOS/`
        println!("cargo::rustc-link-arg=-Wl,-rpath,@executable_path/../Frameworks");
        // Helper executables inside `SeltBrowserEngine.app/Contents/Frameworks/<Helper>.app/Contents/MacOS/`
        println!("cargo::rustc-link-arg=-Wl,-rpath,@executable_path/../../../../Frameworks");
    }
}
