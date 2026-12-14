fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os == "windows" && target_env == "msvc" {
        println!("cargo:rustc-link-arg-bin=optimize_core=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin=optimize_core=/MANIFESTUAC:level='requireAdministrator' uiAccess='false'"
        );
    }
}
