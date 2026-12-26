#[cfg(windows)]
fn main() {
    let sdk =
        std::path::PathBuf::from(std::env::var_os("ProgramFiles(x86)").unwrap()).join("WinFsp");
    println!("cargo:rerun-if-changed=src/native.c");
    println!("cargo:rerun-if-changed=src/security.h");
    println!(
        "cargo:rerun-if-changed={}",
        sdk.join("inc/winfsp").display()
    );
    cc::Build::new()
        .include(sdk.join("inc"))
        .file("src/native.c")
        .compile("lfs_native");
    println!(
        "cargo:rustc-link-search=native={}",
        sdk.join("lib").display()
    );
    println!("cargo:rustc-link-lib=winfsp-x64");
    println!("cargo:rustc-link-lib=advapi32");
}
#[cfg(not(windows))]
fn main() {}
