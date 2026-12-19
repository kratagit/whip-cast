fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=whipcast.rc");
        println!("cargo:rerun-if-changed=../assets/icon.ico");
        embed_resource::compile("whipcast.rc", embed_resource::NONE).manifest_optional().unwrap();
    }
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("gnu")
        && std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
    {
        static_cxx_runtime();
    }
}

/// OpenH264 is C++ and asks for `-lstdc++`, which rustc links dynamically, tying the .exe to
/// MinGW's libstdc++-6.dll. ld searches directory by directory, so a directory holding only the
/// static `libstdc++.a`, searched first, makes that same `-lstdc++` resolve statically.
fn static_cxx_runtime() {
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("static-cxx");
    std::fs::create_dir_all(&out).unwrap();
    for lib in ["libstdc++.a"] {
        let found = std::process::Command::new("gcc")
            .arg(format!("-print-file-name={lib}"))
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|p| std::path::Path::new(p).is_absolute());
        match found {
            Some(path) => {
                std::fs::copy(&path, out.join(lib)).unwrap();
            }
            None => println!("cargo:warning={lib} not found; the .exe will need MinGW's DLL"),
        }
    }
    println!("cargo:rustc-link-search=native={}", out.display());
}
