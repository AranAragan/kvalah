fn main() {
    println!("cargo:rerun-if-changed=src/listener_macos.c");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=src/thermal_macos.m");
        println!("cargo:rustc-link-lib=framework=Foundation");
        cc::Build::new()
            .file("src/thermal_macos.m")
            .warnings_into_errors(true)
            .compile("kvalah_thermal_macos");
        cc::Build::new()
            .file("src/listener_macos.c")
            .warnings_into_errors(true)
            .compile("kvalah_listener_macos");
    }
}
