use super::{Runtime, SECOND, SESSION, Temp, upsert, write_entry};
use island_core::{
    Stage,
    activity::{ActivityId, HostCommand, Presentation},
    geometry::Viewport,
    layout::Monospace,
    stage::Input,
    view::Rect,
};
use island_script::{PluginEvent, PluginRouter};
use std::{sync::mpsc, time::Duration};
use windows::{
    Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0},
        System::Threading::{CreateEventW, WaitForSingleObject},
    },
    core::Owned,
};

fn route_presentations(
    stage: &mut Stage<Monospace>,
    routes: &PluginRouter,
) -> Vec<(ActivityId, Option<Presentation>)> {
    stage
        .drain_presentations()
        .inspect(|(id, value)| {
            routes.send(&id.plugin, PluginEvent::Presentation(id.id.clone(), *value));
        })
        .collect()
}

fn wait_for_plugin(event: &Owned<HANDLE>) {
    // SAFETY: The test owns this event until after Supervisor shuts down both generations.
    let result = unsafe { WaitForSingleObject(**event, 5000) };
    assert_eq!(result, WAIT_OBJECT_0, "waiting for the plugin callback");
}

#[test]
fn reload_keeps_the_successor_expires_the_unclaimed_activity_and_honors_finish() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let plugins = root.0.join("config/plugins");
    // SAFETY: This unnamed auto-reset event is owned by the test and only signaled from Lua.
    let event = unsafe { Owned::new(CreateEventW(None, false, false, None).unwrap()) };
    write_entry(
        &plugins,
        "test.lua",
        "test",
        &format!(
            r#"
        local ffi = require "ffi"
        ffi.cdef "int SetEvent(void*);"
        local function signal() assert(ffi.C.SetEvent(ffi.cast("void*", {})) ~= 0) end
        island.activity {{id="kept", priority=11}}
        island.activity {{id="dropped", priority=12}}
        local finished = island.activity {{id="finished", priority=13}}
        island.on("finish", function() finished:finish(); signal() end)
        island.on("unload", signal)
    "#,
            event.0 as usize
        ),
    );

    // Stall the output consumer immediately after forwarding all three old snapshots.
    // The old generation can still finish its Activity and the coordinator can retire it.
    let (resume, paused) = mpsc::channel();
    let rt = Runtime::start(&root.0, PluginRouter::default(), move |input, tx| {
        let last = upsert(&input, "test", 13);
        tx.send(input).is_ok() && (!last || paused.recv_timeout(10 * SECOND).is_ok())
    });
    let screen = Rect::new(0., 0., 1920., 1080.);
    let mut stage = Stage::new(
        Viewport {
            monitor: screen,
            work: screen,
        },
        true,
        Monospace,
    );
    let [kept, dropped, finished] =
        ["kept", "dropped", "finished"].map(|id| ActivityId::new("test", id));
    let compact = Some(Presentation::Compact);
    for input in rt.until(|i| upsert(i, "test", 13)) {
        stage.handle(input, Duration::ZERO);
    }
    for id in [&kept, &dropped, &finished] {
        assert_eq!(stage.presentation(id), compact);
    }
    route_presentations(&mut stage, &rt.routes);

    rt.post("test", "finish");
    wait_for_plugin(&event); // End has been enqueued behind the stalled consumer.
    write_entry(
        &plugins,
        "test.lua",
        "test",
        r#"
        island.on("presentation", function(id, p)
            if id == "kept" and p == "compact" then
                island.activity {id=id, priority=42}
            elseif id == "dropped" and p == nil then
                island.activity {id="kept", priority=43}
            end
        end)
    "#,
    );
    wait_for_plugin(&event); // The old generation entered its unload callback.
    resume.send(()).unwrap();

    let mut inputs = rt.until(|i| upsert(i, "test", 42));
    let successor = inputs.pop().unwrap();
    assert!(matches!(&successor, Input::Command(HostCommand::Upsert(a)) if a.id == kept));
    assert!(
        inputs
            .iter()
            .any(|i| matches!(i, Input::Reload(id) if &**id == "test"))
    );
    let reload_at = 3 * SECOND;
    for input in inputs {
        stage.handle(input, reload_at);
        assert_eq!(stage.presentation(&kept), compact);
        assert_eq!(stage.presentation(&dropped), compact);
    }
    let finished_on_reload = stage.arbiter().activity(&finished).is_none();
    let on_reload = route_presentations(&mut stage, &rt.routes);
    assert_eq!(stage.next_deadline(), Some(reload_at + SECOND));

    let before_expiry = reload_at + Duration::from_millis(999);
    stage.expire(before_expiry);
    assert_eq!(stage.arbiter().activity(&kept).unwrap().priority, 11);
    assert_eq!(stage.presentation(&kept), compact);
    assert_eq!(stage.presentation(&dropped), compact);
    stage.handle(successor, before_expiry);
    assert_eq!(stage.presentation(&kept), compact);
    assert!(route_presentations(&mut stage, &rt.routes).is_empty());

    stage.expire(reload_at + SECOND);
    assert_eq!(stage.arbiter().activity(&kept).unwrap().priority, 42);
    assert_eq!(stage.presentation(&kept), compact);
    assert!(stage.arbiter().activity(&dropped).is_none());
    assert_eq!(stage.presentation(&dropped), None);
    assert_eq!(stage.next_deadline(), None);
    let on_expiry = route_presentations(&mut stage, &rt.routes);
    for input in rt.until(|i| upsert(i, "test", 43)) {
        stage.handle(input, reload_at + SECOND);
    }
    assert!(
        finished_on_reload,
        "the explicitly finished Activity survived retirement"
    );
    assert_eq!(on_reload, [(finished, None)]);
    assert_eq!(on_expiry, [(dropped, None)]);
}
