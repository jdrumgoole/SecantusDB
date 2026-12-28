//! WiredTiger finds the entry point of `secantus_wt::fs` by name in the
//! running program, so the program has to export it.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let arg = match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("macos") => "-Wl,-exported_symbol,_secantus_wt_file_system",
        _ => "-Wl,--export-dynamic-symbol=secantus_wt_file_system",
    };
    println!("cargo:rustc-link-arg-bins={arg}");
    println!("cargo:rustc-link-arg-tests={arg}");
}
