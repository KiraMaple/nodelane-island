#[path = "../../src/fs_retry.rs"]
mod fs_retry;
use island_core::activity::HostCommand;
use island_script::PluginHost;
use std::{
    fs, io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use windows::Win32::{
    Foundation::{HANDLE, WAIT_OBJECT_0},
    System::Threading::{CreateEventW, SetEvent, WaitForSingleObject},
};

pub(super) struct Gate(OwnedHandle);

impl Gate {
    pub(super) fn new() -> Self {
        // SAFETY: CreateEventW returns a new owned, unnamed auto-reset event.
        Self(unsafe {
            OwnedHandle::from_raw_handle(CreateEventW(None, false, false, None).unwrap().0)
        })
    }

    pub(super) fn raw(&self) -> usize {
        self.0.as_raw_handle() as usize
    }

    pub(super) fn open(&self) {
        // SAFETY: The fixture keeps this event alive until both sides are done.
        unsafe { SetEvent(HANDLE(self.0.as_raw_handle())) }.unwrap();
    }

    pub(super) fn wait(&self) {
        // SAFETY: This event remains owned by self for the entire bounded wait.
        let result = unsafe { WaitForSingleObject(HANDLE(self.0.as_raw_handle()), 5000) };
        assert_eq!(result, WAIT_OBJECT_0);
    }
}

pub struct Fixture {
    pub dir: PathBuf,
}

impl Fixture {
    pub fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("Island runtime {}-{n}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => {
                    fs::create_dir(dir.join("plugins")).unwrap();
                    return Self { dir };
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("creating test directory: {e}"),
            }
        }
    }

    pub fn plugin(&self, id: &str, body: &str) {
        self.plugin_with_header(id, "", body);
    }

    // 必须让 MSVC 的异常真正越过 luaopen_*；Lua 的 error 会走另一条错误处理路径。
    pub fn install_fault_module(&self) {
        let dir = self.dir.join("plugins");
        fs::write(
            dir.join("fault.cpp"),
            r#"extern "C" __declspec(dllexport) int luaopen_fault(struct lua_State*) { throw 42; }"#,
        )
        .unwrap();
        build_fault_module(&dir);
    }

    pub fn plugin_with_header(&self, id: &str, sections: &str, body: &str) {
        fs::write(self.dir.join("plugins").join(format!("{id}.lua")),
            format!("--[[\n==IslandPlugin==\n@id {id}\n@name {id}\n@version 1\n@api 1\n==/IslandPlugin==\n{sections}]]\n{body}")
        ).unwrap();
    }

    pub fn start(&self) -> PluginHost {
        // SAFETY: 临时目录仅包含本测试写入的插件和原生模块。
        unsafe { PluginHost::open(&self.dir) }.unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs_retry::transient(|| fs::remove_dir_all(&self.dir))
            .expect("remove runtime fixture after unloading its DLLs");
    }
}

pub fn next(host: &PluginHost) -> HostCommand {
    host.recv_timeout(Duration::from_secs(5))
        .expect("expected plugin output within five seconds")
}

fn build_fault_module(dir: &Path) {
    let programs = std::env::var_os("ProgramFiles(x86)").unwrap();
    let vswhere = Path::new(&programs).join("Microsoft Visual Studio/Installer/vswhere.exe");
    let vs = Command::new(vswhere)
        .args([
            "-latest",
            "-prerelease",
            "-products",
            "*",
            "-requires",
            "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
            "-utf8",
            "-property",
            "installationPath",
        ])
        .output()
        .unwrap();
    assert!(vs.status.success());
    let vcvars = Path::new(str::from_utf8(&vs.stdout).unwrap().trim())
        .join("VC/Auxiliary/Build/vcvars64.bat");
    fs::write(
        dir.join("build.cmd"),
        concat!(
            "@echo off\r\ncall \"%ISLAND_TEST_VCVARS%\" >nul || exit /b 1\r\n",
            "cl /nologo /utf-8 /MD /LD /W4 /WX /EHs fault.cpp /link /out:fault.dll\r\n",
        ),
    )
    .unwrap();
    let result = Command::new("cmd.exe")
        .current_dir(dir)
        .args(["/d", "/c", r".\build.cmd"])
        .env("ISLAND_TEST_VCVARS", vcvars)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}
