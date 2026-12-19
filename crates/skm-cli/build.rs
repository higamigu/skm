fn main() {
    // Match Linux/macOS's 8 MiB main-thread stack on Windows (where the default is 1 MiB).
    // Unoptimized debug builds of derived clap subcommand parsers can approach 1 MiB.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
        if env == "msvc" {
            println!("cargo:rustc-link-arg=/STACK:8388608");
        } else {
            println!("cargo:rustc-link-arg=-Wl,--stack,8388608");
        }
    }
    println!("cargo:rerun-if-changed=build.rs");
}
