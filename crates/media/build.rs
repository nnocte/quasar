fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        for lib in [
            "VideoToolbox",
            "CoreMedia",
            "CoreVideo",
            "CoreFoundation",
            "CoreGraphics",
            "CoreText",
            "Metal",
            "QuartzCore",
            "IOSurface",
        ] {
            println!("cargo:rustc-link-lib=framework={lib}");
        }
        println!("cargo:rustc-link-lib=dylib=iconv");
    }
}
