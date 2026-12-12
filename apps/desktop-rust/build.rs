fn main() {
    tauri_build::build();

    // `tauri_build` only passes the generated Common Controls v6 manifest
    // resource via `rustc-link-arg-bins`, leaving Windows GNU/LLVM test
    // harnesses without `TaskDialogIndirect` from comctl32 v6 (0xc0000139).
    // Only emit the extra `rustc-link-arg` for GNU `libresource.a` (archive
    // linking deduplicates it); on MSVC, passing `resource.lib` a second
    // time alongside `tauri_build`'s `rustc-link-arg-bins` fails `link.exe`
    // with duplicate resource error CVT1100 / LNK1123.
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some()
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
    {
        if let Some(out_dir) = std::env::var_os("OUT_DIR") {
            let resource = std::path::PathBuf::from(out_dir).join("libresource.a");
            if resource.exists() {
                println!("cargo:rustc-link-arg={}", resource.display());
            }
        }
    }
}
