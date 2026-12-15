mod cargo_profile;

use std::{
    env,
    error::Error,
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    io,
    path::{Path, PathBuf},
    process::Command,
};

fn has_contents(path: &Path, expected: &[u8]) -> io::Result<bool> {
    match fs::read(path) {
        Ok(bytes) => Ok(bytes == expected),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn lua_revision() -> Result<String, Box<dyn Error>> {
    let git = Command::new("git")
        .arg("-C")
        .arg(env::var("LUA_INC")?)
        .args(["rev-parse", "--absolute-git-dir", "HEAD"])
        .output()?;
    if !git.status.success() {
        return Err(format!(
            "initialize LuaJIT with git submodule update --init -- third_party/luajit: {}",
            String::from_utf8_lossy(&git.stderr).trim_end()
        )
        .into());
    }
    let mut lines = str::from_utf8(&git.stdout)?.lines();
    let git_dir = lines.next().ok_or("missing LuaJIT git directory")?;
    println!("cargo::rerun-if-changed={git_dir}/HEAD");
    Ok(lines.next().ok_or("missing LuaJIT revision")?.to_owned())
}

fn build_luajit(out: &Path, pin: &str, cache: &Path) -> Result<(), Box<dyn Error>> {
    let luajit = out.join("luajit");
    let src = luajit.join("src");
    // msvcbuild compiles wildcards, so files removed by a new pin must disappear.
    if luajit.try_exists()? {
        fs::remove_dir_all(&luajit)?;
    }
    fs::create_dir(&luajit)?;
    let status = Command::new("cmd.exe")
        .args(["/d", "/c", r".\build-luajit.cmd"])
        .env("ISLAND_LUA_PIN", pin)
        .status()?;
    if !status.success() {
        return Err(format!("building lua51.dll failed ({status})").into());
    }
    // Publish the DLL and its import library together, after both copies succeed.
    let staging = luajit.join("link");
    fs::create_dir(&staging)?;
    for file in ["lua51.dll", "lua51.lib"] {
        fs::copy(src.join(file), staging.join(file))?;
    }
    if cache.try_exists()? {
        fs::remove_dir_all(cache)?;
    }
    fs::rename(staging, cache)?;
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rerun-if-changed=build-luajit.cmd");
    println!("cargo::rerun-if-changed=../../third_party/luajit/.git");
    println!("cargo::rerun-if-env-changed=LUA_INC");
    if env::var("TARGET")? != "x86_64-pc-windows-msvc" {
        return Err("Island requires x86_64-pc-windows-msvc".into());
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));
    let profile = cargo_profile::profile(&out);
    let pin = lua_revision()?;
    let mut recipe = DefaultHasher::new();
    include_bytes!("build-luajit.cmd").hash(&mut recipe);
    for var in ["CL", "_CL_", "LINK", "_LINK_"] {
        println!("cargo::rerun-if-env-changed={var}");
        env::var_os(var).hash(&mut recipe);
    }
    // Cargo serializes this profile; MSVC can emit different code for identical inputs.
    let root = profile.join("build/island-luajit");
    let cache = root.join(format!("{pin}-{:016x}", recipe.finish()));
    let source = cache.join("lua51.dll");
    let lib = cache.join("lua51.lib");
    for file in [&source, &lib] {
        println!("cargo::rerun-if-changed={}", file.display());
    }
    if !source.try_exists()? || !lib.try_exists()? {
        fs::create_dir_all(root)?;
        build_luajit(&out, &pin, &cache)?;
    }
    println!("cargo::rustc-link-search=native={}", cache.display());
    let dll = fs::read(&source)?;
    let deps = profile.join("deps");
    fs::create_dir_all(&deps)?;
    for dir in [profile, &deps] {
        let dest = dir.join("lua51.dll");
        // Cargo can rebuild Rust's deps directory without otherwise rerunning this script.
        println!("cargo::rerun-if-changed={}", dest.display());
        if !has_contents(&dest, &dll)? {
            fs::copy(&source, dest)?;
        }
    }
    let sdk_lib = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sdk/lib");
    fs::create_dir_all(&sdk_lib)?;
    let dest = sdk_lib.join("lua51.lib");
    println!("cargo::rerun-if-changed={}", dest.display());
    if !has_contents(&dest, &fs::read(&lib)?)? {
        // Debug and release can publish to the same SDK while a Native Module links.
        let staged = sdk_lib.join(format!("lua51-{}.lib", std::process::id()));
        if let Err(err) = fs::copy(lib, &staged).and_then(|_| fs::rename(&staged, dest)) {
            let _ = fs::remove_file(staged);
            return Err(err.into());
        }
    }
    Ok(())
}
