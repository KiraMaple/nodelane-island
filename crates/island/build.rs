use std::{env, error::Error, fs, path::PathBuf, process::Command};

fn main() -> Result<(), Box<dyn Error>> {
    let binary = env!("CARGO_PKG_NAME");
    let dir = if binary == "island" {
        "."
    } else {
        "../../island"
    };
    println!("cargo::rerun-if-changed={dir}/island.rc");
    println!("cargo::rerun-if-changed={dir}/island.ico");
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("missing Cargo OUT_DIR")?);
    // PE 固定版本的每段只有 16 位；字符串保留完整的 workspace 版本（含预发布标记）。
    let major = env!("CARGO_PKG_VERSION_MAJOR").parse::<u16>()?;
    let minor = env!("CARGO_PKG_VERSION_MINOR").parse::<u16>()?;
    let patch = env!("CARGO_PKG_VERSION_PATCH").parse::<u16>()?;
    let resource = include_str!("island.rc")
        .replace("@BINARY@", binary)
        .replace("@NUMERIC_VERSION@", &format!("{major},{minor},{patch},0"))
        .replace("@VERSION@", env!("CARGO_PKG_VERSION"));
    fs::write(out.join("island.rc"), resource)?;
    fs::write(out.join("island.ico"), include_bytes!("island.ico"))?;

    // 普通终端没有开发者命令行的 PATH；SDK 也可能安装在非系统盘。
    let status = Command::new("powershell.exe")
        .current_dir(&out)
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(
            r#"
            $ErrorActionPreference = 'Stop'
            $kits = Get-ItemPropertyValue 'HKLM:\SOFTWARE\Microsoft\Windows Kits\Installed Roots' KitsRoot10
            $rc = Get-Item (Join-Path $kits 'bin\*\x64\rc.exe') |
                Sort-Object { [version]$_.Directory.Parent.Name } -Descending | Select-Object -First 1
            & $rc.FullName /nologo island.rc
            exit $LASTEXITCODE
            "#,
        )
        .status()?;
    if !status.success() {
        return Err(format!("Windows SDK rc.exe failed ({status})").into());
    }
    println!(
        "cargo::rustc-link-arg-bin={binary}={}",
        out.join("island.res").display()
    );
    Ok(())
}
