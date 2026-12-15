use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
};

/// Install the C/FFI test module and its imported sibling in the same directory.
pub fn install(dir: &Path) -> io::Result<()> {
    static BUILD: OnceLock<io::Result<PathBuf>> = OnceLock::new();
    let profile = BUILD
        .get_or_init(build)
        .as_ref()
        .map_err(|e| io::Error::other(e.to_string()))?;
    fs::create_dir_all(dir)?;
    for name in ["island_native_dep.dll", "island_native_fixture.dll"] {
        fs::copy(profile.join(name), dir.join(name))?;
    }
    Ok(())
}

fn build() -> io::Result<PathBuf> {
    // cargo test alone does not build cdylib distribution targets. Keep the outputs
    // away from the test executable so its search path cannot satisfy a missing import.
    const TARGET: &str = "x86_64-pc-windows-msvc";
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/native-fixtures");
    let output = Command::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "build",
            "--locked",
            "--lib",
            "--target",
            TARGET,
            "-p",
            "island-native-dep",
            "-p",
            "island-native-fixture",
            "--target-dir",
        ])
        .arg(&target)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    Ok(target.join(TARGET).join("debug"))
}
