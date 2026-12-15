use super::support::{Fixture, next};
use island_core::{
    activity::{ActivityId, HOST_ALERT_CHANNEL, HostCommand},
    view::ViewKind,
};
use island_script::{PluginEvent, PluginHost, UnloadResult, discover};
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    process::{Command, Stdio},
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{HANDLE, WAIT_OBJECT_0},
    System::Threading::{CreateEventW, SetEvent, WaitForSingleObject},
};

// An immortal LuaJIT trace must die with the fixture process even if an assertion fails.
fn isolated(name: &str, run: impl FnOnce()) {
    const CHILD: &str = "ISLAND_WATCHDOG_TEST";
    if std::env::var(CHILD).as_deref() == Ok(name) {
        run();
        return;
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("watchdog::{name}")])
        .env(CHILD, name)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // SAFETY: Child owns the process handle throughout this bounded wait.
    let status = unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), 20_000) };
    if status != WAIT_OBJECT_0 {
        child.kill().unwrap();
        child.wait().unwrap();
        panic!("isolated watchdog fixture {name} timed out");
    }
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed;"),
        "{stdout}"
    );
}

struct Gate(OwnedHandle);

impl Gate {
    fn new() -> Self {
        // SAFETY: CreateEventW returns a fresh owned, unnamed auto-reset event.
        Self(unsafe {
            OwnedHandle::from_raw_handle(CreateEventW(None, false, false, None).unwrap().0)
        })
    }

    fn raw(&self) -> usize {
        self.0.as_raw_handle() as usize
    }

    fn signal(&self) {
        // SAFETY: self owns this event for the entire call.
        unsafe { SetEvent(HANDLE(self.0.as_raw_handle())) }.unwrap();
    }

    fn wait(&self) {
        // SAFETY: self owns this event for the entire bounded wait.
        let result = unsafe { WaitForSingleObject(HANDLE(self.0.as_raw_handle()), 5000) };
        assert_eq!(result, WAIT_OBJECT_0);
    }
}

const GATES: &str = r#"
    local ffi = require "ffi"
    ffi.cdef[[
        void* GetCurrentProcess(void);
        int DuplicateHandle(void*, void*, void*, void**, unsigned long, int, unsigned long);
        int CloseHandle(void*);
        unsigned long WaitForSingleObject(void*, unsigned long);
        int SetEvent(void*);
    ]]
    local function wait(h)
        -- Keep the wait valid even if the Rust assertion thread unwinds.
        local p, owned = ffi.C.GetCurrentProcess(), ffi.new("void*[1]")
        assert(ffi.C.DuplicateHandle(p,ffi.cast("void*",h),p,owned,0,0,2) ~= 0)
        local result = ffi.C.WaitForSingleObject(owned[0],15000)
        assert(ffi.C.CloseHandle(owned[0]) ~= 0 and result == 0)
    end
    local function signal(h) assert(ffi.C.SetEvent(ffi.cast("void*",h)) ~= 0) end
"#;

const BUSY_API: &str = r#"
    ffi.cdef[[typedef struct {
        uint32_t version, size; void *post, *log;
        void (*busy_begin)(uint64_t); void (*busy_end)(uint64_t);
    } Api;]]
    local api, h = ffi.cast("const Api*", island.native_api()), island.native_handle()
"#;

fn event(host: &PluginHost, plugin: &str, name: &str) {
    assert!(host.send(
        plugin,
        PluginEvent::Custom {
            name: name.into(),
            payload: None
        }
    ));
}

fn activity(host: &PluginHost) -> ActivityId {
    match next(host) {
        HostCommand::Upsert(a) => a.id,
        other => panic!("expected Activity, got {other:?}"),
    }
}

fn banner(host: &PluginHost, plugin: &str) -> ActivityId {
    let cmd = next(host);
    let HostCommand::Alert(a) = cmd else {
        panic!("expected watchdog banner, got {cmd:?}")
    };
    assert_eq!(&*a.id.plugin, HOST_ALERT_CHANNEL);
    assert!(a.id.id.starts_with(&format!(
        "watchdog/{}/",
        host.generation(plugin).unwrap().handle
    )));
    assert_eq!(&*a.channel, HOST_ALERT_CHANNEL);
    let info = host
        .diagnostics()
        .plugins
        .into_iter()
        .find(|p| p.spec.id == plugin)
        .unwrap();
    assert!(matches!(
        info.health,
        island_core::prefs::PluginHealth::Warning {
            watchdog_hits: 1..,
            ..
        }
    ));
    assert!(
        matches!(&a.views.expanded.center.unwrap().kind, ViewKind::Text(t) if t.content.contains(plugin))
    );
    a.id
}

#[test]
fn lua_spin_does_not_starve_another_plugins_callbacks_or_repeat_its_banner() {
    isolated(
        "lua_spin_does_not_starve_another_plugins_callbacks_or_repeat_its_banner",
        || {
            let f = Fixture::new();
            f.plugin("spin", "island.activity{id='entered'}; while true do end");
            f.plugin(
                "fast",
                r#"
            local ticks = 0
            island.every(1, function() ticks = ticks + 1 end)
            island.on("ping", function() island.activity{id=tostring(ticks)} end)
        "#,
            );
            let host = f.start();
            assert_eq!(activity(&host), ActivityId::new("spin", "entered"));
            event(&host, "fast", "ping");
            let first = activity(&host);
            banner(&host, "spin");
            let g = host.generation("spin").unwrap();
            assert!(g.is_active() && g.busy_for().unwrap() >= Duration::from_secs(2));
            event(&host, "fast", "ping");
            let second = activity(&host);
            assert_eq!((&*first.plugin, &*second.plugin), ("fast", "fast"));
            assert!(second.id.parse::<u32>().unwrap() > first.id.parse().unwrap());
            assert!(host.recv_timeout(Duration::from_millis(2250)).is_none());
        },
    );
}

#[test]
fn busy_end_restarts_two_seconds_and_a_second_stall_in_the_same_vm_reports_again() {
    isolated(
        "busy_end_restarts_two_seconds_and_a_second_stall_in_the_same_vm_reports_again",
        || {
            let gate = Gate::new();
            let again_entered = Gate::new();
            let f = Fixture::new();
            f.plugin("slow", "island.activity{id='old'}");
            let spec = || discover(&f.dir).unwrap().plugins.pop().unwrap();
            let mut host = PluginHost::new().unwrap();
            // SAFETY: This generation only publishes the test Activity above.
            unsafe { host.load(spec(), None) }.unwrap();
            assert_eq!(activity(&host), ActivityId::new("slow", "old"));
            f.plugin(
                "slow",
                &format!(
                    r#"{GATES}{BUSY_API}
            island.on("again", function()
                signal({again})
                wait({gate})
                island.activity{{id="done"}}
            end)
            api.busy_begin(h); api.busy_begin(h); api.busy_end(h)
            island.activity{{id="exempt"}}
            wait({gate})
            api.busy_end(h)
            island.activity{{id="resumed"}}
            wait({gate})
        "#,
                    gate = gate.raw(),
                    again = again_entered.raw()
                ),
            );
            // SAFETY: The replacement calls only the matching ABI 2 table and the live fixture event.
            let previous = unsafe { host.reload(spec(), None) }.unwrap();
            assert_eq!(previous, UnloadResult::Exited);
            let g = host.generation("slow").unwrap();
            assert_eq!(activity(&host), ActivityId::new("slow", "exempt"));
            assert!(host.recv_timeout(Duration::from_millis(2300)).is_none());
            assert_eq!(g.busy_depth.load(Ordering::Acquire), 1);
            assert!(g.busy_for().is_none());
            let end = Instant::now();
            gate.signal();
            assert_eq!(activity(&host), ActivityId::new("slow", "resumed"));
            // Observe readiness without taking the first banner. The second episode
            // must survive outbox coalescing and have a distinct id for the Arbiter.
            // SAFETY: host owns this manual-reset event for the entire bounded wait.
            let ready =
                unsafe { WaitForSingleObject(HANDLE(host.wake_handle().as_raw_handle()), 5000) };
            assert_eq!(ready, WAIT_OBJECT_0);
            assert!(end.elapsed() >= Duration::from_secs(2));
            gate.signal();

            event(&host, "slow", "again");
            again_entered.wait();
            thread::sleep(Duration::from_millis(2250));
            let first = banner(&host, "slow");
            assert_ne!(first, banner(&host, "slow"));
            assert_eq!(host.generation("slow").unwrap().handle, g.handle);
            gate.signal();
            assert_eq!(activity(&host), ActivityId::new("slow", "done"));
            assert_eq!(host.unload("slow"), UnloadResult::Exited);
        },
    );
}

#[test]
fn short_callbacks_in_one_dispatch_share_the_two_second_deadline() {
    isolated(
        "short_callbacks_in_one_dispatch_share_the_two_second_deadline",
        || {
            let f = Fixture::new();
            f.plugin(
                "batch",
                r#"
                local ffi = require "ffi"
                ffi.cdef[[void Sleep(unsigned long);]]
                for _ = 1, 18 do
                    island.on("batch", function() ffi.C.Sleep(250) end)
                end
                island.on("batch", function() island.activity{id="done"} end)
                island.activity{id="ready"}
            "#,
            );
            let mut host = f.start();
            assert_eq!(activity(&host), ActivityId::new("batch", "ready"));
            event(&host, "batch", "batch");
            banner(&host, "batch");
            assert_eq!(activity(&host), ActivityId::new("batch", "done"));
            assert!(host.try_recv().is_none());
            assert_eq!(host.unload("batch"), UnloadResult::Exited);
        },
    );
}

#[test]
fn unmatched_busy_after_a_lua_error_expires_at_the_pump_boundary() {
    isolated(
        "unmatched_busy_after_a_lua_error_expires_at_the_pump_boundary",
        || {
            let (entered, release) = (Gate::new(), Gate::new());
            let f = Fixture::new();
            f.plugin(
                "unpaired",
                &format!(
                    r#"{GATES}{BUSY_API}
                    local function hold() signal({entered}); wait({release}) end
                    island.on("fail", function()
                        api.busy_begin(h); api.busy_begin(h); error("unpaired busy")
                    end)
                    island.on("fail", hold)
                    island.on("next", function() hold(); island.activity{{id="done"}} end)
                    island.activity{{id="ready"}}
                "#,
                    entered = entered.raw(),
                    release = release.raw(),
                ),
            );
            let mut host = f.start();
            assert_eq!(activity(&host), ActivityId::new("unpaired", "ready"));
            let g = host.generation("unpaired").unwrap();
            event(&host, "unpaired", "fail");
            assert!(matches!(next(&host), HostCommand::Alert(a)
                if a.id == ActivityId::new(HOST_ALERT_CHANNEL, "unpaired")));
            entered.wait();
            assert_eq!(g.busy_depth.load(Ordering::Acquire), 2);
            assert!(g.busy_for().is_none());

            // The first event is already dispatching. This post belongs to the next batch.
            event(&host, "unpaired", "next");
            release.signal();
            entered.wait();
            assert_eq!(g.busy_depth.load(Ordering::Acquire), 0);
            assert!(g.busy_for().is_some());
            banner(&host, "unpaired");
            release.signal();
            assert_eq!(activity(&host), ActivityId::new("unpaired", "done"));
            assert_eq!(host.unload("unpaired"), UnloadResult::Exited);
        },
    );
}

#[test]
fn outbox_backpressure_exempts_only_the_waiting_producer() {
    isolated(
        "outbox_backpressure_exempts_only_the_waiting_producer",
        || {
            let (full, release_producer, release_peer) = (Gate::new(), Gate::new(), Gate::new());
            let peer_ready = Gate::new();
            let f = Fixture::new();
            f.plugin(
                "full",
                &format!(
                    r#"{GATES}
            for i=1,256 do island.activity{{id=tostring(i)}} end
            signal({})
            island.activity{{id="space"}}
            wait({})
        "#,
                    full.raw(),
                    release_producer.raw()
                ),
            );
            f.plugin(
                "peer",
                &format!(
                    "{GATES}\nsignal({}); wait({})",
                    peer_ready.raw(),
                    release_peer.raw()
                ),
            );
            let mut host = f.start();
            full.wait();
            peer_ready.wait();
            // Leave every snapshot slot occupied through both original deadlines.
            thread::sleep(Duration::from_millis(2600));
            assert!(host.generation("full").unwrap().busy_for().is_none());
            banner(&host, "peer");
            let resumed = Instant::now();
            let batch = host.drain();
            assert_eq!(batch.len(), 256);
            assert!(batch.iter().all(|c| matches!(c, HostCommand::Upsert(_))));
            assert_eq!(activity(&host), ActivityId::new("full", "space"));
            banner(&host, "full");
            assert!(resumed.elapsed() >= Duration::from_secs(2));
            release_producer.signal();
            release_peer.signal();
            assert_eq!(host.unload("full"), UnloadResult::Exited);
            assert_eq!(host.unload("peer"), UnloadResult::Exited);
        },
    );
}
