fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        cc::Build::new()
            .file("src/macos.m")
            .flag("-fobjc-arc")
            .compile("quota_native");
        println!("cargo:rerun-if-changed=src/macos.m");
        println!("cargo:rustc-link-lib=framework=AppKit");
        println!("cargo:rustc-link-lib=framework=CoreGraphics");
    }
    println!(
        "cargo:rustc-env=CODEX_TARGET={}",
        std::env::var("TARGET").expect("Cargo target")
    );
    tauri_build::build()
}
