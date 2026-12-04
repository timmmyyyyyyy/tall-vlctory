use std::{env, fs, path::{Path, PathBuf}};

fn main() {
    println!("cargo:rerun-if-changed=../../tests/fixtures/reference-data/bcpack");

    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let workspace = manifest.join("../..");
    let source = workspace.join("tests/fixtures/reference-data/bcpack");
    if !source.is_dir() {
        return;
    }

    let target = env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
            out.ancestors().nth(4).expect("OUT_DIR must be under target/").to_path_buf()
        });
    let destination = target.join("paths/bcpack");
    copy_tree(&source, &destination).expect("copy BCPack reference data into target/paths/bcpack");
}

fn copy_tree(source: &Path, destination: &Path) -> std::io::Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        if from.is_dir() {
            copy_tree(&from, &to)?;
        } else if fs::read(&from)? != fs::read(&to).unwrap_or_default() {
            fs::copy(from, to)?;
        }
    }
    Ok(())
}
