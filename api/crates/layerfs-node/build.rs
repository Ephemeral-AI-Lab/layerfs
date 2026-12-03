fn main() {
    napi_build::setup();
    // Cargo 1.85.1 does not pass napi-build's cdylib linker arguments
    // to the cdylib example, so supply dynamic lookup for that target too.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg=-Wl,-undefined,dynamic_lookup");
    }
}
