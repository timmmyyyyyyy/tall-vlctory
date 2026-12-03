use std::{env, fs, path::PathBuf, process::Command};

const SKIP_ENV: &str = "VICTORY_SKIP_FIDELITYFX_DOWNLOAD";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../scripts/fetch-fidelityfx.ps1");
    println!("cargo:rerun-if-env-changed={SKIP_ENV}");

    // Keep every VIctory-generated runtime directory under the shared
    // target/paths root, independent of the selected Cargo build profile.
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
    for name in ["audio", "shaders", "pipelines", "diagnostics", "temp", "fidelityfx"] {
        let directory = paths.join(name);
        fs::create_dir_all(&directory)
            .unwrap_or_else(|error| panic!("cannot create {}: {error}", directory.display()));
    }
    println!("cargo:rustc-env=VICTORY_TARGET_PATHS={}", paths.display());

    // The vendor SDK is optional at runtime, but is staged automatically for
    // native Windows builds so FSR 4K works without a manual SDK path.
    if env::var("CARGO_CFG_TARGET_OS").ok().as_deref() != Some("windows") {
        return;
    }
    if !cfg!(windows) {
        println!("cargo:warning=FidelityFX SDK download skipped: the build host is not Windows");
        return;
    }

    let destination = paths.join("fidelityfx/signedbin");
    println!("cargo:rerun-if-changed={}", destination.display());
    if env::var_os(SKIP_ENV).is_some_and(|value| value != "0") {
        println!("cargo:warning=FidelityFX SDK download skipped because {SKIP_ENV} is set");
        return;
    }

    let manifest_dir =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("Cargo sets CARGO_MANIFEST_DIR"));
    let workspace = manifest_dir
        .join("../..")
        .canonicalize()
        .expect("locating the VIctory workspace root");
    let script = workspace.join("scripts/fetch-fidelityfx.ps1");
    if !script.is_file() {
        println!("cargo:warning=FidelityFX SDK downloader is missing: {}", script.display());
        return;
    }

    println!(
        "cargo:warning=Preparing AMD FidelityFX SDK v2.4.0 in {}",
        destination.display()
    );
    let result = Command::new("powershell.exe")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&script)
        .arg("-Destination")
        .arg(&destination)
        .status();

    match result {
        Ok(status) if status.success() => {}
        Ok(status) => println!(
            "cargo:warning=FidelityFX SDK download failed (PowerShell exit {status}); compilation will continue, but -Fsr4K needs the SDK files"
        ),
        Err(error) => println!(
            "cargo:warning=Could not launch the FidelityFX SDK downloader: {error}; compilation will continue, but -Fsr4K needs the SDK files"
        ),
    }
}
