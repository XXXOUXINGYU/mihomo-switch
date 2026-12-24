fn main() {
    println!("cargo:rerun-if-changed=icons");
    println!("cargo:rerun-if-changed=tauri.conf.json");
    println!("cargo:rerun-if-changed=icon-source-tight.png");
    println!("cargo:rerun-if-changed=windows-app-manifest.xml");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    if target_os == "windows" && target_env == "msvc" {
        // tauri-build only links its Windows resource (which contains the
        // Common Controls v6 manifest) into binaries. Unit-test executables
        // and examples link Tauri too, so they need the same manifest or they
        // fail at load time with STATUS_ENTRYPOINT_NOT_FOUND (0xC0000139).
        //
        // Drop the manifest from Tauri's resource and embed it through the
        // linker for every target so there is no duplicate manifest resource.
        let attributes = tauri_build::Attributes::new()
            .windows_attributes(tauri_build::WindowsAttributes::new_without_app_manifest());
        tauri_build::try_build(attributes).expect("failed to run tauri-build");

        let manifest =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("windows-app-manifest.xml");
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTINPUT:{}", manifest.display());
    } else {
        tauri_build::build();
    }
}
