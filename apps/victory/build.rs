use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set by Cargo"));
    let mut build_dir = out.as_path();
    while build_dir.file_name().is_some_and(|name| name != std::ffi::OsStr::new("build")) {
        build_dir = build_dir.parent().expect("OUT_DIR must be below Cargo's build directory");
    }
    let profile = build_dir.parent().expect("build directory has a profile parent");
    let mut target_root = profile.parent().expect("profile directory has a target parent").to_path_buf();
    let target_triple = env::var("TARGET").unwrap_or_default();
    if target_root.file_name().and_then(|name| name.to_str()) == Some(target_triple.as_str()) {
        target_root = target_root.parent().expect("target triple directory has a target root").to_path_buf();
    }
    let paths = target_root.join("paths");
    for name in ["audio", "shaders", "pipelines", "diagnostics", "temp"] {
        let directory = paths.join(name);
        fs::create_dir_all(&directory)
            .unwrap_or_else(|error| panic!("cannot create {}: {error}", directory.display()));
    }
    println!("cargo:rustc-env=VICTORY_TARGET_PATHS={}", paths.display());
}
