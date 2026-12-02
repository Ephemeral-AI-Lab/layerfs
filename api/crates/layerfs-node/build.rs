fn main() {
    napi_build::setup();
    // Cargo 1.85.1 does not pass napi-build's `rustc-cdylib-link-arg` to cdylib examples (`test_addon`),
    // and `rustc-link-arg-examples` reaches only binary examples.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg=-Wl,-undefined,dynamic_lookup");
    }
}
