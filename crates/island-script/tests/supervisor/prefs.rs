use super::{SESSION, Temp, receive_until, upsert, write_entry_with_header};
use island_core::prefs::{ActionId, PrefsNode, PreviewRequest, PreviewUnavailable, SettingValue};
use island_script::{PluginRouter, PrefsUpdate, RuntimePaths, Supervisor};
use std::{os::windows::io::AsRawHandle, sync::mpsc, time::Duration};
use windows::Win32::{
    Foundation::{HANDLE, WAIT_OBJECT_0},
    System::Threading::WaitForSingleObject,
};

#[test]
fn coordinator_delivers_write_intents_from_a_stage_router_cloned_before_writer_installation() {
    let _session = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let root = Temp::new();
    let paths = RuntimePaths {
        config_dir: root.0.join("config"),
        development: Some(root.0.join("config/plugins")),
        state_dir: root.0.join("state"),
        shadow_root: root.0.join("shadow"),
    };
    write_entry_with_header(
        &paths.config_dir.join("plugins"),
        "business.lua",
        "business",
        "==Settings==\nn = { type='number', label='Value', default=3 }\n==/Settings==\n",
        r#"
        island.preferences { mount = function(ctx) return {
            view = function() return island.prefs.page { tabs = {{ id = "main", title = "edit", children = {
                island.prefs.number { value = 3, on_change = function(n) ctx.config.set("n",n) end },
            } }} } end,
        } end }
        island.activity { priority = 43 }
    "#,
    );
    let mut coordinator = PluginRouter::default();
    let stage = coordinator.clone();
    let (writes, received) = mpsc::channel();
    coordinator.set_config_writer(move |spec, key, intent| {
        writes
            .send((spec.id.clone(), key.to_owned(), intent.clone()))
            .unwrap();
        intent.ok_or_else(|| "expected a set".into())
    });
    let (tx, rx) = mpsc::channel();
    // SAFETY: The supervisor owns its temporary shadow root and only loads the test-owned plugin.
    let supervisor =
        unsafe { Supervisor::start(paths, coordinator, move |i| tx.send(i).is_ok()) }.unwrap();
    receive_until(&rx, |i| upsert(i, "business", 43));
    let session = stage.open_preferences("business").unwrap().unwrap();
    // SAFETY: The session owns this manual-reset event through the bounded wait.
    assert_eq!(
        unsafe { WaitForSingleObject(HANDLE(session.wake_handle().as_raw_handle()), 5000) },
        WAIT_OBJECT_0
    );
    let Some(PrefsUpdate::Page(page)) = session.try_take() else {
        panic!("expected the mounted page")
    };
    let [
        PrefsNode::Input {
            on_change: id @ ActionId::Inline(_),
            ..
        },
    ] = &page.tabs[0].children[..]
    else {
        panic!()
    };
    assert!(session.action(id.clone(), Some(SettingValue::Integer(4))));
    assert_eq!(
        received.recv_timeout(Duration::from_secs(5)).unwrap(),
        ("business".to_owned(), "n".to_owned(), Some(4.into()))
    );
    supervisor.shutdown().unwrap();
    assert_eq!(session.try_take(), Some(PrefsUpdate::Closed));
    let request = PreviewRequest::Activity {
        channel: "default".into(),
    };
    assert_eq!(
        stage
            .request_preview("business", request)
            .unwrap()
            .try_take(),
        Some(Err(PreviewUnavailable::NotRunning))
    );
}
