use super::prepare;
use crate::{PluginEvent, PluginHost, UnloadResult, discover};
use island_core::activity::HostCommand;
#[path = "files.rs"]
mod files;
#[path = "../common/native_fixture.rs"]
mod native_fixture;
use files::Files;
use std::{
    fs, io,
    path::Path,
    thread,
    time::{Duration, Instant},
};

const MAIN: &str = "island_native_fixture.dll";
const DEP: &str = "island_native_dep.dll";

#[test]
fn directory_generation_publishes_only_dlls_with_their_relative_paths() {
    let f = Files::new();
    let entry = f.entry(Path::new("插件/init.lua"), "test", "");
    let source = entry.parent().unwrap();
    native_fixture::install(source).unwrap();
    fs::create_dir(source.join("子")).unwrap();
    fs::copy(source.join(DEP), source.join("子/资料.DlL")).unwrap();
    fs::write(source.join("子/helper.lua"), "return 1").unwrap();
    let spec = discover(&f.0).unwrap().plugins.remove(0);
    let root = f.0.join("shadow");
    let first = prepare(&root, &spec, 10, true).unwrap();
    assert_eq!(first, root.join("test/10"));
    for relative in [MAIN, DEP, "子/资料.DlL"] {
        assert_eq!(
            fs::read(first.join(relative)).unwrap(),
            fs::read(source.join(relative)).unwrap()
        );
    }
    assert!(!first.join("init.lua").exists());
    assert!(!first.join("子/helper.lua").exists());
    fs::remove_file(source.join("子/资料.DlL")).unwrap();
    assert_eq!(
        prepare(&root, &spec, 10, true).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert!(first.join("子/资料.DlL").is_file());
    assert!(!prepare(&root, &spec, 11, true).unwrap().join("子").exists());
}

#[test]
fn single_file_includes_visible_sibling_dlls_and_rejects_a_stale_entry() {
    let f = Files::new();
    let entry = f.entry(Path::new("single.lua"), "single", "");
    let source = entry.parent().unwrap();
    native_fixture::install(source).unwrap();
    fs::create_dir(source.join("another")).unwrap();
    fs::write(source.join("another/pending.dll"), b"unfinished").unwrap();
    fs::write(source.join(".pending.dll"), b"unfinished").unwrap();
    let spec = discover(&f.0).unwrap().plugins.remove(0);
    let root = f.0.join("shadow");
    let dir = prepare(&root, &spec, 1, false).unwrap();
    assert_eq!(dir.read_dir().unwrap().count(), 2);
    assert!(dir.join(MAIN).is_file() && dir.join(DEP).is_file());
    fs::write(entry, "return 'new entry'").unwrap();
    assert_eq!(
        prepare(&root, &spec, 2, false).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(root.join("single").read_dir().unwrap().count(), 1);
}

#[test]
fn retries_a_linker_writer_or_an_unlocked_partial_pe_then_copies_the_complete_set() {
    let f = Files::new();
    let entry = f.entry(Path::new("native/init.lua"), "native", "");
    let source = entry.parent().unwrap();
    native_fixture::install(source).unwrap();
    let spec = discover(&f.0).unwrap().plugins.remove(0);
    let root = f.0.join("shadow");
    let path = source.join(DEP);
    let bytes = fs::read(&path).unwrap();
    for (generation, writer) in [(1, true), (2, false)] {
        let lock = if writer {
            // A linker may allow other readers but still hold a writable handle.
            Some(fs::File::options().write(true).open(&path).unwrap())
        } else {
            fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
            None
        };
        thread::scope(|s| {
            s.spawn(|| {
                thread::sleep(Duration::from_millis(65));
                if writer {
                    drop(lock)
                } else {
                    fs::write(&path, &bytes).unwrap()
                }
            });
            let dir = prepare(&root, &spec, generation, true).unwrap();
            assert_eq!(fs::read(dir.join(DEP)).unwrap(), bytes);
            assert_eq!(
                fs::read(dir.join(MAIN)).unwrap(),
                fs::read(source.join(MAIN)).unwrap()
            );
        });
    }
}

#[test]
fn a_persistent_entry_write_lock_times_out_without_publishing_or_leaving_staging() {
    let f = Files::new();
    let entry = f.entry(Path::new("one.lua"), "one", "");
    let spec = discover(&f.0).unwrap().plugins.remove(0);
    let root = f.0.join("shadow");
    let writer = fs::File::options().write(true).open(&entry).unwrap();
    let start = Instant::now();
    assert_eq!(
        prepare(&root, &spec, 1, false).unwrap_err().raw_os_error(),
        Some(32)
    );
    assert!((Duration::from_millis(480)..Duration::from_secs(2)).contains(&start.elapsed()));
    assert_eq!(root.join("one").read_dir().unwrap().count(), 0);
    drop(writer);
    assert!(prepare(&root, &spec, 1, false).unwrap().is_dir());
}

#[test]
fn rebuilding_both_source_dlls_leaves_the_running_shadow_callable() {
    let f = Files::new();
    let entry = f.entry(
        Path::new("开发/init.lua"),
        "live",
        r#"
        local c = require "island_native_fixture"
        local ffi = require "ffi"
        ffi.cdef [[ uint32_t fixture_next(void); ]]
        local lib = ffi.load(island.native("island_native_fixture.dll"))
        assert(c.next() == 1)
        island.on("step", function() island.activity { id=tostring(lib.fixture_next()) } end)
        island.activity { id="ready" }
    "#,
    );
    let source = entry.parent().unwrap();
    native_fixture::install(source).unwrap();
    let spec = discover(&f.0).unwrap().plugins.remove(0);
    let shadow = prepare(&f.0.join("shadow"), &spec, 1, true).unwrap();
    let mut host = PluginHost::new().unwrap();
    // SAFETY: The VM runs this test's entry and the fixture copied by prepare.
    unsafe { host.load(spec, Some(&shadow)) }.unwrap();
    let expect_activity = |expected: &str| {
        let command = host.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            matches!(&command, HostCommand::Upsert(s) if s.id.id.as_ref() == expected),
            "{command:?}"
        );
    };
    expect_activity("ready");
    // Truncate in place: Windows would refuse either write if it backed a live image.
    for name in [MAIN, DEP] {
        fs::write(source.join(name), b"").expect("linker can replace the source image");
    }
    assert!(host.send(
        "live",
        PluginEvent::Custom {
            name: "step".into(),
            payload: None
        }
    ));
    expect_activity("2");
    native_fixture::install(source).unwrap();
    assert_eq!(host.unload("live"), UnloadResult::Exited);
    fs::remove_dir_all(shadow).unwrap();
}
