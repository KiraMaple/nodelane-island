//! Exercise the low-level PluginHost with real, simultaneously resident shadow DLLs.
#[path = "shadow/files.rs"]
mod files;
#[path = "../src/fs_retry.rs"]
mod fs_retry;
#[path = "common/native_fixture.rs"]
mod native_fixture;
use files::Files;
use island_core::activity::HostCommand;
use island_script::{PluginEvent, PluginHost, UnloadResult, discover};
use std::{
    ffi::OsString,
    fs,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::Ordering,
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{HANDLE, MAX_PATH, WAIT_OBJECT_0},
        System::{
            LibraryLoader::{GetModuleFileNameW, GetModuleHandleW},
            Threading::{
                CreateEventW, OpenThread, SetEvent, THREAD_SYNCHRONIZE, WaitForSingleObject,
            },
        },
    },
    core::{HSTRING, Owned},
};

const MAIN: &str = "原生/组件%TEMP%🐚-island_native_fixture.dll";
const DEP: &str = "原生/island_native_dep.dll";
const UNUSED: &str = "原生/unused.dll";
const BODY: &str = r#"
local ffi = require "ffi"
ffi.cdef [[ uint32_t fixture_next(void); int SetEvent(void*);
            unsigned long WaitForSingleObject(void*, unsigned long); ]]
local cfg = island.settings
local function cmodule() return require "原生.组件%TEMP%🐚-island_native_fixture" end
local function namespace()
    local path = island.native("原生/组件%TEMP%🐚-ISLAND_NATIVE_FIXTURE.DLL"):gsub("shadow", "SHADOW")
    return ffi.load(path)
end
local c, lib
if cfg.ffi_first then
    lib = namespace()
    assert(lib.fixture_next() == 1)
    c = cmodule()
    assert(c.next() == 2)
else
    c = cmodule()
    assert(c.next() == 1)
    lib = namespace()
    assert(lib.fixture_next() == 2)
end
local next_value = lib.fixture_next
lib = nil
collectgarbage("collect")
sentinel = c.guard(function(count)
    if count == 4 then ffi.C.SetEvent(ffi.cast("void*", cfg.collected)) end
end)
island.on("step", function() island.activity {id=tostring(next_value())} end)
if cfg.release ~= 0 then
    island.on("unload", function()
        assert(ffi.C.WaitForSingleObject(ffi.cast("void*", cfg.release), 5000) == 0)
    end)
end
island.activity {id="ready"}
"#;

fn event() -> Owned<HANDLE> {
    // SAFETY: The new unnamed event belongs to the test through the plugin thread's exit.
    unsafe { Owned::new(CreateEventW(None, true, false, None).unwrap()) }
}

fn loaded(path: &Path) -> bool {
    // SAFETY: This queries a module by its exact absolute path without acquiring a reference.
    unsafe { GetModuleHandleW(&HSTRING::from(path)) }.is_ok()
}

fn module_filename(path: &Path) -> PathBuf {
    let mut name = vec![0u16; 32768];
    // SAFETY: The running plugin holds a loader reference. The wide buffer is writable
    // for the advertised length and GetModuleFileNameW returns the initialized count.
    let n = unsafe {
        let module = GetModuleHandleW(&HSTRING::from(path)).unwrap();
        GetModuleFileNameW(Some(module), &mut name)
    } as usize;
    assert!((1..name.len()).contains(&n));
    PathBuf::from(OsString::from_wide(&name[..n]))
}

fn ready(host: &PluginHost, expected: &str) {
    let command = host
        .recv_timeout(Duration::from_secs(5))
        .expect("plugin output");
    assert!(
        matches!(&command, HostCommand::Upsert(s) if s.id.id.as_ref() == expected),
        "{command:?}"
    );
}

fn install(dir: &Path) {
    let nested = dir.join("原生");
    native_fixture::install(&nested).unwrap();
    fs::rename(nested.join("island_native_fixture.dll"), dir.join(MAIN)).unwrap();
    fs::copy(dir.join(DEP), dir.join(UNUSED)).unwrap();
}

#[test]
fn source_dlls_require_an_explicit_cpath_and_receive_no_loader_files()
-> Result<(), Box<dyn std::error::Error>> {
    let f = Files::in_temp("Island 自定义 cpath");
    let source = f.0.join("plugins/explicit");
    native_fixture::install(&source)?;
    let shadow = f.0.join("shadow/explicit/1");
    fs::create_dir_all(&shadow)?;
    fs::write(shadow.join("broken.dll"), b"incomplete image")?;
    f.entry(
        Path::new("explicit/init.lua"),
        "explicit",
        &format!(
            r#"
        assert(not pcall(require, "broken"))
        assert(not pcall(require, "island_native_fixture"))
        package.cpath = [[{}]]
        assert(require("island_native_fixture").next() == 1)
        island.activity {{id="ready"}}
    "#,
            source.join("?.dll").display()
        ),
    );
    let spec = discover(&f.0)?.plugins.remove(0);
    let mut host = PluginHost::new()?;
    // SAFETY: 仅加载本测试构建的原生模块；损坏的 DLL 无法执行。
    unsafe { host.load(spec, Some(&shadow)) }?;
    ready(&host, "ready");
    for name in ["island_native_fixture.dll", "island_native_dep.dll"] {
        let path = source.join(name).canonicalize()?;
        assert_eq!(module_filename(&path).canonicalize()?, path);
    }
    assert_eq!(source.read_dir()?.count(), 3);
    assert_eq!(host.unload("explicit"), UnloadResult::Exited);
    assert_eq!(shadow.read_dir()?.count(), 1);
    fs::remove_dir_all(source)?;
    Ok(())
}

// Set ISLAND_TEST_SHADOW_PARENT to a writable parent on another volume to test that layout.
fn alternate_volume(f: &Files) -> Option<Files> {
    std::env::var_os("ISLAND_TEST_SHADOW_PARENT").map(|parent| {
        let dir = Path::new(&parent).join(f.0.file_name().unwrap());
        fs::create_dir(&dir).unwrap();
        Files(dir)
    })
}

#[test]
fn require_and_ffi_bind_unicode_siblings_while_an_abandoned_generation_is_still_loaded() {
    let f = Files::new();
    f.entry_with_header(
        Path::new("native/init.lua"),
        "native",
        concat!(
            "==Settings==\n",
            "release = { type='number', label='Release event', default=0 }\n",
            "collected = { type='number', label='Finalizer event', default=0 }\n",
            "ffi_first = { type='toggle', label='Load FFI first', default=false }\n",
            "==/Settings==\n",
        ),
        BODY,
    );
    let mut spec = discover(&f.0).unwrap().plugins.remove(0);
    let alternate = alternate_volume(&f);
    let base = alternate.as_ref().unwrap_or(&f);
    let component = "long-parent-".repeat(10);
    let shadow = base
        .0
        .join(&component)
        .join(&component)
        .join("shadow/native");
    let first = shadow.join("1");
    let second = shadow.join("2");
    for dir in [&first, &second] {
        install(dir);
    }
    let old_gc = event();
    let new_gc = event();
    let release = event();
    spec.settings
        .insert("release".into(), (release.0 as isize as i64).into());
    spec.settings
        .insert("collected".into(), (old_gc.0 as isize as i64).into());
    let mut host = PluginHost::new().unwrap();
    // SAFETY: Both VM generations run only BODY with the fixture DLLs and test-owned events.
    unsafe { host.load(spec.clone(), Some(&first)) }.unwrap();
    ready(&host, "ready");
    let step = || PluginEvent::Custom {
        name: "step".into(),
        payload: None,
    };
    assert!(host.send("native", step()));
    ready(&host, "3");
    let tid = host
        .generation("native")
        .unwrap()
        .thread_id
        .load(Ordering::Acquire);
    // SAFETY: Only request wait access to the plugin thread, to observe exit after its finalizer.
    let old_thread = unsafe { Owned::new(OpenThread(THREAD_SYNCHRONIZE, false, tid).unwrap()) };
    assert_eq!(
        host.unload_with_timeout("native", Duration::from_millis(10)),
        UnloadResult::Abandoned
    );
    host.drain();
    spec.settings.insert("release".into(), 0.into());
    spec.settings.insert("ffi_first".into(), true.into());
    spec.settings
        .insert("collected".into(), (new_gc.0 as isize as i64).into());
    // SAFETY: The successor uses a separately copied pair of the same trusted fixtures.
    unsafe { host.load(spec, Some(&second)) }.unwrap();
    ready(&host, "ready");
    for dir in [&first, &second] {
        for file in [MAIN, DEP] {
            let original = dir.join(file).canonicalize().unwrap();
            let reported = module_filename(&original);
            let units = reported.as_os_str().encode_wide().count();
            eprintln!("Loaded {file} from a path of {units} UTF-16 code units");
            assert!(
                units > MAX_PATH as usize,
                "loaded path has {units} UTF-16 units: {reported:?}"
            );
            assert!(
                reported.starts_with(dir) || reported.starts_with(dir.canonicalize().unwrap()),
                "GetModuleFileNameW returned {reported:?} outside {dir:?}"
            );
            assert_eq!(reported.canonicalize().unwrap(), original);
        }
        assert!(!loaded(&dir.join(UNUSED)));
    }
    // SAFETY: These are live test-owned synchronization handles. No thread is terminated.
    unsafe {
        SetEvent(*release).unwrap();
        assert_eq!(WaitForSingleObject(*old_thread, 5000), WAIT_OBJECT_0);
        assert_eq!(WaitForSingleObject(*old_gc, 0), WAIT_OBJECT_0);
    }
    fs::remove_dir_all(first).expect("old module and its dependency were released");
    assert!(host.send("native", step()));
    ready(&host, "3");
    assert_eq!(host.unload("native"), UnloadResult::Exited);
    // SAFETY: The successor's C userdata signals this live event from lua_close.
    assert_eq!(unsafe { WaitForSingleObject(*new_gc, 0) }, WAIT_OBJECT_0);
    fs::remove_dir_all(second).expect("successor released its own references after lua_close");
}

#[test]
fn a_read_only_native_directory_loads_without_installing_loader_files_beside_it() {
    let f = Files::new();
    f.entry(
        Path::new("readonly.lua"),
        "readonly",
        r#"
        local ffi = require "ffi"
        ffi.cdef [[ uint32_t fixture_next(void); ]]
        local c = require "组件%TEMP%🐚-island_native_fixture"
        local lib = ffi.load(island.native("组件%TEMP%🐚-ISLAND_NATIVE_FIXTURE.DLL"))
        assert(c.next() == 1 and lib.fixture_next() == 2)
        island.activity {id="ready"}
    "#,
    );
    let alternate = alternate_volume(&f);
    let root = alternate.as_ref().unwrap_or(&f).0.join("installed");
    install(&root);
    let dir = root.join("原生");
    // Deny file and directory creation on this fixture. The parent still allows cleanup.
    let acl = Command::new("icacls.exe")
        .arg(&dir)
        .args(["/deny", "*S-1-1-0:(WD,AD)"])
        .output()
        .unwrap();
    assert!(
        acl.status.success(),
        "{}",
        String::from_utf8_lossy(&acl.stderr)
    );
    assert_eq!(
        fs::File::create_new(dir.join("probe")).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    let spec = discover(&f.0).unwrap().plugins.remove(0);
    let mut host = PluginHost::new().unwrap();
    // SAFETY: The read-only directory contains the test's fixture and its imported DLL.
    unsafe { host.load(spec, Some(&dir)) }.unwrap();
    ready(&host, "ready");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);
    assert_eq!(host.unload("readonly"), UnloadResult::Exited);
}

#[test]
fn an_abrupt_process_exit_leaves_loader_files_in_the_generation() {
    const TEST: &str = "an_abrupt_process_exit_leaves_loader_files_in_the_generation";
    const CHILD_ROOT: &str = "ISLAND_SHADOW_EXIT_TEST_ROOT";
    const GENERATION: &str = "影子 🐚 & %TEMP%;/shadow/disposable/1";
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        let root = Path::new(&root);
        let spec = discover(root).unwrap().plugins.remove(0);
        let mut host = PluginHost::new().unwrap();
        let generation = root.join(GENERATION);
        // SAFETY: The parent installed this test's own module and entry.
        unsafe { host.load(spec, Some(&generation)) }.unwrap();
        ready(&host, "ready");
        for name in ["island_native_fixture.dll", "island_native_dep.dll"] {
            let path = root.join("extra").join(name).canonicalize().unwrap();
            assert_eq!(module_filename(&path).canonicalize().unwrap(), path);
        }
        // Exit without running VM or loader destructors, as after a native crash.
        std::process::exit(0);
    }
    // 自定义模板用分号分隔；本代默认模板中的分号必须保持为路径字面量。
    let f = Files::in_temp("Island custom cpath");
    let alternate = alternate_volume(&f);
    let base = alternate.as_ref().unwrap_or(&f);
    let extra = base.0.join("extra");
    native_fixture::install(&extra).unwrap();
    base.entry(
        Path::new("disposable.lua"),
        "disposable",
        &format!(
            r#"
        local ffi = require "ffi"
        ffi.cdef [[ uint32_t fixture_next(void); ]]
        local lib = ffi.load(island.native("原生/组件%TEMP%🐚-island_native_fixture.dll"))
        assert(lib.fixture_next() == 1)
        package.cpath = package.cpath .. [[;{}]]
        assert(require("./原生/组件%TEMP%🐚-island_native_fixture").next() == 2)
        assert(require("island_native_fixture").next() == 1)
        island.activity {{id="ready"}}
    "#,
            extra.join("?.dll").display()
        ),
    );
    let generation = base.0.join(GENERATION);
    install(&generation);
    let system_temp = f.0.join("临时 %TEMP%");
    fs::create_dir(&system_temp).unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST])
        .env(CHILD_ROOT, &base.0)
        .env("TMP", &system_temp)
        .env("TEMP", &system_temp)
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{}{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    assert_eq!(system_temp.read_dir().unwrap().count(), 0);
    assert_eq!(extra.read_dir().unwrap().count(), 2);
    // 异常退出后，原生子目录和自定义路径的私有激活上下文都留在本代目录。
    assert_eq!(generation.read_dir().unwrap().count(), 2);
    fs::remove_dir_all(&generation).expect("one directory removes the abandoned loader artifacts");
    assert!(!generation.exists());
}

#[test]
fn two_active_plugins_have_independent_c_and_ffi_counters() {
    let f = Files::new();
    let body = r#"
        local ffi = require "ffi"
        ffi.cdef [[ uint32_t fixture_next(void); ]]
        local lib = ffi.load(island.native("island_native_fixture.dll"))
        local c = require "island_native_fixture"
        island.on("step", function() island.activity {id=tostring(c.next())} end)
        island.activity {id=tostring(lib.fixture_next())}
    "#;
    for id in ["left", "right"] {
        f.entry(&Path::new(id).join("init.lua"), id, body);
    }
    let mut host = PluginHost::new().unwrap();
    for spec in discover(&f.0).unwrap().plugins {
        let dir = f.0.join("shadow").join(&spec.id).join("1");
        native_fixture::install(&dir).unwrap();
        // SAFETY: Each VM uses the test's Lua entry and its own copy of the fixture DLLs.
        unsafe { host.load(spec, Some(&dir)) }.unwrap();
        ready(&host, "1");
    }
    for id in ["left", "right"] {
        assert!(host.send(
            id,
            PluginEvent::Custom {
                name: "step".into(),
                payload: None
            }
        ));
        ready(&host, "2");
    }
    for id in ["left", "right"] {
        assert_eq!(host.unload(id), UnloadResult::Exited);
    }
}

#[test]
fn a_missing_module_or_luaopen_export_leaves_both_loaders_usable() {
    let f = Files::new();
    f.entry(
        Path::new("failures.lua"),
        "failures",
        r#"
        local ffi = require "ffi"
        assert(not pcall(require, "missing"))
        local ok, err = pcall(require, "island_native_dep")
        assert(not ok and tostring(err):find("luaopen_island_native_dep", 1, true))
        assert(not pcall(ffi.load, island.native("missing.dll")))
        ffi.cdef [[ uint32_t fixture_next(void); ]]
        assert(ffi.load(island.native("island_native_fixture.dll")).fixture_next() == 1)
        local c = require "./island_native_fixture"
        assert(c.next() == 2)
        assert(type(c.guard()) == "userdata")
        collectgarbage("collect")
        assert(c.next() == 4)
        island.activity {id="recovered"}
    "#,
    );
    let spec = discover(&f.0).unwrap().plugins.remove(0);
    let dir = f.0.join("shadow/failures/1");
    native_fixture::install(&dir).unwrap();
    let mut host = PluginHost::new().unwrap();
    // SAFETY: The test calls only the controlled DLLs installed above.
    unsafe { host.load(spec, Some(&dir)) }.unwrap();
    ready(&host, "recovered");
    assert_eq!(host.unload("failures"), UnloadResult::Exited);
    fs::remove_dir_all(dir).unwrap();
}
