use anyhow::{Result, ensure};
use island_win::registry::CurrentUserKey;
use std::{env, ffi::OsString, os::windows::ffi::OsStrExt, path::Path};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE: &str = "NodeLane Island";

pub(crate) fn enabled() -> Result<bool> {
    enabled_in(&CurrentUserKey::new(RUN_KEY)?, &env::current_exe()?)
}

pub(crate) fn set_enabled(enabled: bool) -> Result<()> {
    set_enabled_in(
        &CurrentUserKey::new(RUN_KEY)?,
        &env::current_exe()?,
        enabled,
    )
}

fn quoted_exe(exe: &Path) -> OsString {
    let mut command = OsString::from("\"");
    command.push(exe);
    command.push("\"");
    command
}

fn enabled_in(key: &CurrentUserKey, exe: &Path) -> Result<bool> {
    Ok(key.string_eq_ignore_case(VALUE, &quoted_exe(exe))?)
}

fn set_enabled_in(key: &CurrentUserKey, exe: &Path, enabled: bool) -> Result<()> {
    if enabled {
        let command = quoted_exe(exe);
        // Run 限制的是含引号的整条命令；注册表能写入更长的值，但登录时无法保证执行。
        ensure!(
            command.encode_wide().count() <= 260,
            "启动命令超过 Windows 的 260 字符限制，请将 NodeLane Island 移至较短的路径"
        );
        key.set_string(VALUE, &command)?;
    } else if enabled_in(key, exe)? {
        // Run 项按用户共享。旧副本的迟到关闭操作不能删除已接管自启的新版本。
        key.delete_value(VALUE)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    use std::{
        ffi::OsStr,
        os::windows::ffi::OsStringExt,
        path::PathBuf,
        process,
        time::{SystemTime, UNIX_EPOCH},
    };

    struct TestKey {
        key: CurrentUserKey,
        reg_path: String,
    }

    impl TestKey {
        fn new(label: &str) -> Result<Self> {
            let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
            let path = format!(
                r"Software\Island.Test.Autostart.{}.{label}.{unique}",
                process::id()
            );
            Ok(Self {
                key: CurrentUserKey::new(&path)?,
                reg_path: format!(r"HKCU\{path}"),
            })
        }

        fn reg(&self, action: &str, args: &[&str]) -> Result<String> {
            let output = process::Command::new("reg.exe")
                .arg(action)
                .arg(&self.reg_path)
                .args(args)
                .output()?;
            ensure!(output.status.success(), "reg {action} failed: {output:?}");
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        }
    }

    impl Drop for TestKey {
        fn drop(&mut self) {
            let _ = self.key.delete_leaf();
        }
    }

    #[test]
    fn run_limit_includes_quotes_and_counts_utf16_units_before_replacing_the_value() -> Result<()> {
        let fixture = TestKey::new("length")?;
        let key = &fixture.key;
        let exe = PathBuf::from(format!("C:\\{}\\Island.exe", "🌊".repeat(122)));
        assert_eq!(quoted_exe(&exe).encode_wide().count(), 260);
        set_enabled_in(key, &exe, true)?;
        assert!(set_enabled_in(key, &exe.with_file_name("Island2.exe"), true).is_err());
        assert!(enabled_in(key, &exe)?);
        Ok(())
    }

    #[test]
    fn toggling_is_idempotent_and_preserves_other_values() -> Result<()> {
        let fixture = TestKey::new("toggle")?;
        let key = &fixture.key;
        let exe = env::current_exe()?;
        assert!(!enabled_in(key, &exe)?);
        set_enabled_in(key, &exe, false)?;
        assert!(
            !key.delete_leaf()?,
            "reading or disabling created an absent key"
        );
        key.set_string("Neighbor", OsStr::new("keep"))?;

        // An old installation can have spaces, non-ASCII, and unpaired UTF-16.
        let mut old_exe = OsString::from(r"C:\Program Files\");
        old_exe.push(r"目录\".repeat(96));
        old_exe.push(OsString::from_wide(&[0xd800]));
        old_exe.push(".exe");
        let old_command = quoted_exe(Path::new(&old_exe));
        let quote = u16::from(b'"');
        let expected: Vec<_> = [quote]
            .into_iter()
            .chain(old_exe.encode_wide())
            .chain([quote])
            .collect();
        assert!(old_command.encode_wide().eq(expected));
        key.set_string(VALUE, &old_command)?;
        assert_eq!(key.read_string(VALUE)?, Some(old_command));
        assert!(!enabled_in(key, &exe)?);
        set_enabled_in(key, &exe, false)?;
        assert!(enabled_in(key, Path::new(&old_exe))?);

        for _ in 0..2 {
            set_enabled_in(key, &exe, true)?;
            assert!(enabled_in(key, &exe)?);
            let command = key.read_string(VALUE)?.unwrap();
            assert!(
                command.encode_wide().eq([quote]
                    .into_iter()
                    .chain(exe.as_os_str().encode_wide())
                    .chain([quote]))
            );
        }
        for _ in 0..2 {
            set_enabled_in(key, &exe, false)?;
            assert!(!enabled_in(key, &exe)?);
            assert_eq!(key.read_string(VALUE)?, None);
        }
        assert_eq!(key.read_string("Neighbor")?, Some("keep".into()));
        assert!(key.delete_leaf()?);
        assert!(!key.delete_leaf()?);
        Ok(())
    }

    #[test]
    fn matches_the_full_expanded_command_and_replaces_foreign_values() -> Result<()> {
        let fixture = TestKey::new("types")?;
        let key = &fixture.key;
        let system_root = PathBuf::from(env::var_os("SystemRoot").context("SystemRoot missing")?);
        let expanded_exe = system_root.join(r"Été\Island.exe");
        let exe = env::current_exe()?;
        let enable_and_check = || -> Result<()> {
            set_enabled_in(key, &exe, true)?;
            let listing = fixture.reg("query", &["/v", VALUE])?;
            assert!(
                listing
                    .lines()
                    .filter_map(|line| line.trim_start().strip_prefix("NodeLane Island"))
                    .any(|data| data.split_ascii_whitespace().next() == Some("REG_SZ")),
                "{listing}"
            );
            assert_eq!(key.read_string(VALUE)?, Some(quoted_exe(&exe)));
            assert!(enabled_in(key, &exe)?);
            Ok(())
        };
        for (kind, data, matches) in [
            ("REG_EXPAND_SZ", r#""%SystemRoot%\été\ISLAND.EXE""#, true),
            ("REG_EXPAND_SZ", r#""%SystemRoot%\Other.exe""#, false),
            ("REG_DWORD", "1", false),
            ("REG_MULTI_SZ", r"first\0second", false),
        ] {
            fixture.reg("add", &["/v", VALUE, "/t", kind, "/d", data, "/f"])?;
            assert_eq!(enabled_in(key, &expanded_exe)?, matches, "{kind} {data}");
            enable_and_check()?;
        }
        let expected_exe = Path::new(r"C:\Été\Island.exe");
        key.set_string(VALUE, OsStr::new(""))?;
        assert!(!enabled_in(key, expected_exe)?);
        enable_and_check()?;
        let mut changed_case = quoted_exe(Path::new(r"c:\ÉTÉ\island.EXE"));
        key.set_string(VALUE, &changed_case)?;
        assert!(enabled_in(key, expected_exe)?);
        changed_case.push(" --stats");
        key.set_string(VALUE, &changed_case)?;
        assert!(!enabled_in(key, expected_exe)?);
        enable_and_check()?;
        assert!(key.delete_leaf()?);
        Ok(())
    }
}
