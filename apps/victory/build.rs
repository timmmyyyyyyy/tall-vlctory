use std::env;
use std::path::PathBuf;
use std::process::Command;

const SKIP_ENV: &str = "VICTORY_SKIP_FIDELITYFX_DOWNLOAD";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../scripts/fetch-fidelityfx.ps1");
    println!("cargo:rerun-if-env-changed={SKIP_ENV}");

    if env::var("CARGO_CFG_TARGET_OS").ok().as_deref() != Some("windows") {
        return;
    }
    if !cfg!(windows) {
        println!("cargo:warning=FidelityFX SDK download skipped: the build host is not Windows");
        return;
    }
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
    let destination = workspace.join("target/paths/fidelityfx/signedbin");
    println!("cargo:rerun-if-changed={}", destination.display());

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
