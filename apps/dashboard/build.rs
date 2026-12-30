fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let mut bridge = cc::Build::new();
        println!("cargo:rerun-if-changed=src/platform/macos/player.h");
        println!("cargo:rerun-if-changed=../clipboard.m");
        bridge.file("../clipboard.m");
        for file in ["desktop", "microphone", "player"] {
            let path = format!("src/platform/macos/{file}.m");
            println!("cargo:rerun-if-changed={path}");
            bridge.file(path);
        }
        bridge
            .flag("-fobjc-arc")
            .flag("-fblocks")
            .compile("dashboard_macos");
        for framework in [
            "AppKit",
            "AVFoundation",
            "CoreFoundation",
            "CoreMedia",
            "CoreVideo",
            "CoreImage",
            "CoreGraphics",
        ] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
    if std::env::var("TARGET").unwrap().ends_with("windows-msvc") {
        // Enable composited child windows on supported Windows versions.
        let manifest =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("dashboard.manifest");
        println!("cargo:rerun-if-changed=dashboard.manifest");
        println!("cargo:rustc-link-arg=/MANIFESTINPUT:{}", manifest.display());
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTUAC:level='asInvoker' uiAccess='false'");
    }
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        println!("cargo:rerun-if-changed=../../assets/clipp.rc");
        println!("cargo:rerun-if-changed=../../assets/clipp.ico");
        embed_resource::compile("../../assets/clipp.rc", ["CLIPP_DASHBOARD"])
            .manifest_optional()
            .expect("embed dashboard icon");
    }
    slint_build::compile_with_config(
        "ui/app.slint",
        slint_build::CompilerConfiguration::new().with_style("fluent-dark".into()),
    )
    .expect("compile dashboard interface");
}
