fn main() {
    println!("cargo:rerun-if-changed=src/listener_macos.c");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        cc::Build::new()
            .file("src/listener_macos.c")
            .warnings_into_errors(true)
            .compile("kvalah_listener_macos");
    }
}
