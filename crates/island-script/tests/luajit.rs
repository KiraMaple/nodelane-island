use island_script::{trusted_vm, verify_runtime};
use mlua::{Error, Result};

#[test]
fn reports_the_linked_luajit_version() -> Result<()> {
    assert!(verify_runtime()?.starts_with("LuaJIT 2.1."));
    Ok(())
}

#[test]
fn luajit_ffi_calls_win32() -> Result<()> {
    // SAFETY: GetCurrentProcessId takes no arguments and returns a Win32 DWORD.
    let pid = unsafe { trusted_vm() }
        .load(
            r#"
            local ffi = require("ffi")
            ffi.cdef[[unsigned long GetCurrentProcessId(void);]]
            return ffi.C.GetCurrentProcessId()
            "#,
        )
        .eval::<u32>()?;
    assert_eq!(pid, std::process::id());
    Ok(())
}

#[test]
fn missing_dll_export_preserves_the_vm() -> Result<()> {
    // SAFETY: The chunk only looks up a symbol in the linked LuaJIT DLL.
    let lua = unsafe { trusted_vm() };
    let error = lua
        .load(
            r#"
            local ffi = require("ffi")
            ffi.cdef[[void island_missing_export(void);]]
            return ffi.load("lua51").island_missing_export
            "#,
        )
        .exec()
        .unwrap_err();
    assert!(
        matches!(error, Error::RuntimeError(ref msg) if msg.contains("island_missing_export")),
        "{error}"
    );
    assert_eq!(lua.load("return 6 * 7").eval::<u32>()?, 42);
    Ok(())
}
