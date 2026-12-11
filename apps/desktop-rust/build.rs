fn main() {
    tauri_build::build();

    // `tauri_build` only passes the generated Common Controls v6 manifest
    // resource via `rustc-link-arg-bins`, leaving Windows test harnesses
    // without `TaskDialogIndirect` from comctl32 v6 (0xc0000139).
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        if let Some(out_dir) = std::env::var_os("OUT_DIR") {
            let out = std::path::PathBuf::from(out_dir);
            for candidate in ["resource.lib", "libresource.a"] {
                let resource = out.join(candidate);
                if resource.exists() {
                    println!("cargo:rustc-link-arg={}", resource.display());
                    break;
                }
            }
        }
    }
}
