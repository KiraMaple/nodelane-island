use super::*;

// 只在子进程中等待自身退出，保证顶层一直阻塞，且不占用 CPU。
const BLOCK: &str = r#"
    local ffi = require "ffi"
    ffi.cdef "void *GetCurrentProcess(void); unsigned long WaitForSingleObject(void *, unsigned long);"
    island.activity {priority=11}
    ffi.C.WaitForSingleObject(ffi.C.GetCurrentProcess(), 0xffffffff)
"#;

#[test]
fn blocked_initializers_share_one_reload_and_shutdown_deadline() {
    let root = Temp::new();
    assert_eq!(run_child(&root.0, "batch"), 0);
    assert!(
        fs::read(root.0.join("state/initializing.plugin"))
            .unwrap()
            .is_empty()
    );
}

pub(super) fn check_batch(root: &Path) {
    let blocked = ["a", "b", "c"];
    for id in blocked {
        write_entry(
            &root.join("config/plugins"),
            &format!("{id}.lua"),
            id,
            BLOCK,
        );
    }
    healthy(root);
    let start = Instant::now();
    let rt = Runtime::open(root);
    let initial = rt.until(|i| upsert(i, "healthy", 31));
    let first = start.elapsed();
    println!("healthy first Upsert: {first:?}");
    assert!(first < SECOND, "healthy plugin waited for a sibling");
    let remaining: Vec<_> = blocked
        .into_iter()
        .filter(|id| !initial.iter().any(|i| upsert(i, id, 11)))
        .map(|id| (id, 11))
        .collect();
    if !remaining.is_empty() {
        rt.until_upserts(&remaining);
    }
    let old = blocked.map(|id| rt.routes.generation(id).unwrap());
    let healthy = rt.routes.generation("healthy").unwrap();
    let start = Instant::now();
    rt.host.as_ref().unwrap().reload_all();
    let seen = rt.until(|i| upsert(i, "healthy", 31));
    let handover = start.elapsed();
    println!("healthy reload Upsert: {handover:?}");
    assert!(
        handover < SECOND,
        "healthy Activity missed its grace period"
    );
    assert_eq!(
        seen.iter()
            .filter(|i| matches!(i, Input::Reload(_)))
            .count(),
        4
    );
    rt.until_upserts(&blocked.map(|id| (id, 11)));
    let reload = start.elapsed();
    println!("reload batch: {reload:?}");
    assert!((SECOND..2 * SECOND).contains(&reload));
    for (id, generation) in blocked.into_iter().zip(old) {
        assert!(generation.abandoned.load(Ordering::Acquire));
        assert!(!generation.is_active());
        assert_ne!(rt.routes.generation(id).unwrap().handle, generation.handle);
        assert_eq!(generation_dirs(root, id).len(), 2);
    }
    assert!(!healthy.abandoned.load(Ordering::Acquire));
    assert_ne!(
        rt.routes.generation("healthy").unwrap().handle,
        healthy.handle
    );
    rt.wait_for_scan();
    assert_eq!(generation_dirs(root, "healthy").len(), 1);
    let old = blocked.map(|id| rt.routes.generation(id).unwrap());
    let start = Instant::now();
    drop(rt);
    let shutdown = start.elapsed();
    println!("shutdown batch: {shutdown:?}");
    assert!((SECOND..2 * SECOND).contains(&shutdown));
    assert!(old.iter().all(|g| g.abandoned.load(Ordering::Acquire)));
    assert!(generation_dirs(root, "healthy").is_empty());
}

#[test]
fn locked_shadows_share_one_cleanup_window_after_all_handovers_and_on_shutdown() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let ids = ["a", "b", "c"];
    for id in ids {
        write_entry(
            &root.0.join("config/plugins"),
            &format!("{id}.lua"),
            id,
            "island.activity {priority=11}",
        );
    }
    let hold_current = || {
        ids.map(|id| {
            let file = generation_dirs(&root.0, id)
                .into_iter()
                .map(|dir| dir.join("locked"))
                .find(|path| !path.exists())
                .unwrap();
            fs::File::options()
                .write(true)
                .create_new(true)
                .share_mode(FILE_SHARE_READ.0)
                .open(file)
                .unwrap()
        })
    };
    let rt = Runtime::open(&root.0);
    let expected = ids.map(|id| (id, 11));
    rt.until_upserts(&expected);
    let _old = hold_current();
    let start = Instant::now();
    rt.host.as_ref().unwrap().reload_all();
    rt.until_upserts(&expected);
    let handover = start.elapsed();
    rt.wait_for_scan();
    let reload = start.elapsed();

    let _current = hold_current();
    let start = Instant::now();
    drop(rt);
    let shutdown = start.elapsed();
    println!("locked shadows: handover {handover:?}, reload {reload:?}, shutdown {shutdown:?}");
    assert!(handover < fs_retry::WINDOW, "交接等待了清理重试");
    assert!(reload < SECOND && shutdown < SECOND, "清理重试按目录累加");
}

#[test]
fn a_batch_larger_than_one_windows_wait_set_retires_every_generation() {
    use windows::Win32::System::SystemServices::MAXIMUM_WAIT_OBJECTS;
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let dir = root.0.join("config/plugins");
    let ids: Vec<_> = (0..=MAXIMUM_WAIT_OBJECTS)
        .map(|i| format!("p{i}"))
        .collect();
    for id in &ids {
        write_entry(
            &dir,
            &format!("{id}.lua"),
            id,
            "island.activity {priority=11}",
        );
    }
    let rt = Runtime::open(&root.0);
    let expected: Vec<_> = ids.iter().map(|id| (id.as_str(), 11)).collect();
    rt.until_upserts(&expected);
    let old: Vec<_> = ids
        .iter()
        .map(|id| rt.routes.generation(id).unwrap())
        .collect();
    rt.host.as_ref().unwrap().reload_all();
    rt.until_upserts(&expected);
    rt.wait_for_scan();
    for (id, g) in ids.iter().zip(old) {
        assert!(!g.abandoned.load(Ordering::Acquire));
        assert_ne!(rt.routes.generation(id).unwrap().handle, g.handle);
        assert_eq!(generation_dirs(&root.0, id).len(), 1);
    }
}

#[test]
fn callback_exit_during_a_siblings_initialization_identifies_the_callback_owner() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    for case in ["callback-exit", "reload-exit"] {
        let root = Temp::new();
        assert_eq!(run_child(&root.0, case), 38);
        assert_eq!(
            fs::read(root.0.join("state/initializing.plugin")).unwrap(),
            b"fault\n"
        );
        let dir = root.0.join("config/plugins");
        write_entry(&dir, "a.lua", "a", "island.activity {priority=21}");
        write_entry(&dir, "fault.lua", "fault", "");
        let rt = Runtime::open(&root.0);
        let seen = rt.until(|i| upsert(i, "a", 21));
        assert!(seen.iter().any(|i| banner(i, &["Safe Mode", "fault"])));
        assert!(rt.routes.generation("fault").is_none());
    }
}

pub(super) fn exit_in_callback(root: &Path, reload: bool) {
    let dir = root.join("config/plugins");
    write_entry(&dir, "a.lua", "a", BLOCK);
    write_entry(
        &dir,
        "fault.lua",
        "fault",
        r#"local ffi = require "ffi"
           ffi.cdef "void ExitProcess(unsigned int);"
           island.on("ready", function() island.activity {priority=13} end)
           island.on("halt", function() ffi.C.ExitProcess(38) end)
           island.activity {priority=12}"#,
    );
    let rt = Runtime::open(root);
    rt.until_upserts(&[("a", 11), ("fault", 12)]);
    if reload {
        rt.host.as_ref().unwrap().reload_plugin("fault");
        rt.until(|i| upsert(i, "fault", 12));
    }
    // 由普通回调确认顶层已返回，此时唯一未完成的入口是 a。
    rt.post("fault", "ready");
    rt.until(|i| upsert(i, "fault", 13));
    assert_eq!(
        fs::read(root.join("state/initializing.plugin")).unwrap(),
        b"a\n"
    );
    rt.post("fault", "halt");
    rt.until(|_| false);
}

#[test]
fn interrupted_initializer_is_identified_even_with_other_pending_plugins() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    assert_eq!(run_child(&root.0, "overlap-init"), 36);
    assert_eq!(
        fs::read(root.0.join("state/initializing.plugin")).unwrap(),
        b"fault\n"
    );
    for id in ["a", "z"] {
        fs::remove_file(root.0.join(format!("config/plugins/{id}.lua"))).unwrap();
    }
    write_entry(&root.0.join("config/plugins"), "fault.lua", "fault", "");
    let rt = Runtime::open(&root.0);
    let seen = rt.until(|i| upsert(i, "healthy", 31));
    assert!(seen.iter().any(|i| banner(i, &["Safe Mode", "fault"])));
    assert!(rt.routes.generation("fault").is_none());
}

pub(super) fn interrupt_initializer(root: &Path) {
    use windows::{
        Win32::System::Threading::{CreateEventW, SetEvent},
        core::Owned,
    };
    // SAFETY: 子进程持有事件，插件只借用它等待其他顶层代码进入。
    let event = unsafe { Owned::new(CreateEventW(None, true, false, None).unwrap()) };
    let dir = root.join("config/plugins");
    for id in ["a", "z"] {
        write_entry(&dir, &format!("{id}.lua"), id, BLOCK);
    }
    write_entry(
        &dir,
        "fault.lua",
        "fault",
        &format!(
            r#"
        local ffi = require "ffi"
        ffi.cdef "unsigned long WaitForSingleObject(void *, unsigned long); void ExitProcess(unsigned int);"
        island.activity {{priority=12}}
        assert(ffi.C.WaitForSingleObject(ffi.cast("void *", {}), 0xffffffff) == 0)
        ffi.C.ExitProcess(36)
    "#,
            event.0 as usize
        ),
    );
    healthy(root);
    let rt = Runtime::open(root);
    rt.until_upserts(&[("a", 11), ("fault", 12), ("healthy", 31), ("z", 11)]);
    assert_eq!(
        fs::read(root.join("state/initializing.plugin")).unwrap(),
        b"\n"
    );
    // SAFETY: 事件由本函数持有，置位后只有 fault 会调用 ExitProcess。
    unsafe { SetEvent(*event).unwrap() };
    rt.until(|_| false);
}
