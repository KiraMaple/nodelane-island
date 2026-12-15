use super::support::{Fixture, Gate, next};
use island_core::activity::HostCommand;
use island_script::{Credentials, PluginEvent, PluginHost, UnloadResult, discover};
use std::{fs, sync::Mutex, time::Duration};

// 真实 CredMan 对同一用户可见，独立前缀的写入测试也串行执行。
static TEST: Mutex<()> = Mutex::new(());

struct Cleanup(Vec<Credentials>);
impl Drop for Cleanup {
    fn drop(&mut self) {
        for store in &self.0 {
            for slot in store.list().unwrap() {
                store.delete(&slot).unwrap();
            }
        }
    }
}

fn store(f: &Fixture, id: &str) -> Credentials {
    let origin = Credentials::file_origin(&f.dir.join(format!("plugins/{id}.lua"))).unwrap();
    let store = Credentials::with_prefix(&origin, id).unwrap();
    assert!(store.list().unwrap().is_empty());
    store
}

#[test]
fn abandoned_vm_cannot_access_its_successors_credentials() {
    let _guard = TEST.lock().unwrap();
    let f = Fixture::new();
    let cleanup = Cleanup(vec![store(&f, "fixture")]);
    let gate = Gate::new();
    let done = Gate::new();
    let mut host = PluginHost::new().unwrap();
    f.plugin(
        "fixture",
        &format!(
            r#"
            local ffi, s = require "ffi", island.secrets
            ffi.cdef[[unsigned long WaitForSingleObject(void*,unsigned long); int SetEvent(void*);]]
            island.activity {{id="old"}}
            assert(ffi.C.WaitForSingleObject(ffi.cast("void*",{}),5000)==0)
            local set = pcall(s.set, "a", "late")
            local deleted = pcall(s.delete, "b")
            if not (set or deleted or pcall(s.get, "a") or pcall(s.has, "b") or pcall(s.list)) then
                ffi.C.SetEvent(ffi.cast("void*",{}))
            end
            "#,
            gate.raw(),
            done.raw()
        ),
    );
    let spec = || discover(&f.dir).unwrap().plugins.remove(0);
    // SAFETY: 仅加载上述隔离夹具，事件句柄一直由测试持有。
    unsafe { host.load(spec(), None) }.unwrap();
    assert!(matches!(next(&host), HostCommand::Upsert(a) if &*a.id.id == "old"));
    assert_eq!(
        host.unload_with_timeout("fixture", Duration::ZERO),
        UnloadResult::Abandoned
    );
    assert!(matches!(next(&host), HostCommand::End(id) if &*id.id == "old"));
    f.plugin(
        "fixture",
        r#"island.secrets.set("a", "current"); island.secrets.set("b", "current"); island.activity{id="new"}"#,
    );
    // SAFETY: 新代与旧代只使用本次测试的独立凭据前缀。
    unsafe { host.load(spec(), None) }.unwrap();
    assert!(matches!(next(&host), HostCommand::Upsert(a) if &*a.id.id == "new"));
    gate.open();
    done.wait();
    // 同一 @id 从其他目录接管时不得读到原凭据，切回原路径仍可访问。
    assert_eq!(host.unload("fixture"), UnloadResult::Exited);
    let other = Fixture::new();
    other.plugin(
        "fixture",
        r#"assert(not island.secrets.has("a") and #island.secrets.list()==0); island.activity{id="other"}"#,
    );
    // SAFETY: 仅运行上面的无写入探针。
    unsafe { host.load(discover(&other.dir).unwrap().plugins.remove(0), None) }.unwrap();
    assert!(matches!(next(&host), HostCommand::End(id) if &*id.id == "new"));
    assert!(matches!(next(&host), HostCommand::Upsert(a) if &*a.id.id == "other"));
    for slot in ["a", "b"] {
        assert_eq!(cleanup.0[0].get(slot).unwrap().unwrap(), b"current");
    }
    assert_eq!(host.unload("fixture"), UnloadResult::Exited);
}

#[test]
fn a_secret_ref_resolves_offline_and_two_live_vms_only_access_their_own_slots() {
    let _guard = TEST.lock().unwrap();
    let fixture = Fixture::new();
    let cleanup = Cleanup(["first", "second"].map(|id| store(&fixture, id)).to_vec());
    let mut host = PluginHost::new().unwrap();
    for id in ["first", "second"] {
        fs::write(
            fixture.dir.join(format!("plugins/{id}.lua")),
            format!(
                r#"
--[[
==IslandPlugin==
@id {id}
@name {id}
@version 1
@api 1
==/IslandPlugin==
==Settings==
token = {{type="secret_ref", default="", label="令牌"}}
==/Settings==
]]
local s = island.secrets
assert(not s.has("token") and s.get("token") == nil and #s.list() == 0)
s.set("token", "{id}\0\255")
island.on("check", function()
  assert(s.has("token") and s.get("token") == "{id}\0\255" and s.list()[1] == "token")
  assert(s.delete("token") and not s.delete("token") and #s.list() == 0)
  island.activity {{id="deleted"}}
end)
island.activity {{id="stored"}}
"#
            ),
        )
        .unwrap();
    }
    let config = fixture.dir.join("config.toml");
    for spec in discover(&fixture.dir).unwrap().plugins {
        let id = spec.id.clone();
        assert_eq!(
            Credentials::setting_slot(&spec, "token").as_deref(),
            Some("token")
        );
        // SAFETY: Both scripts are the fixture above and use only their private CredMan prefix.
        unsafe { host.load(spec, None) }.unwrap();
        assert!(
            matches!(next(&host), HostCommand::Upsert(a) if a.id.plugin.as_ref() == id && a.id.id.as_ref() == "stored")
        );
    }
    for id in ["first", "second"] {
        host.send(
            id,
            PluginEvent::Custom {
                name: "check".into(),
                payload: None,
            },
        );
        assert!(
            matches!(next(&host), HostCommand::Upsert(a) if a.id.plugin.as_ref() == id && a.id.id.as_ref() == "deleted")
        );
    }
    for id in ["first", "second"] {
        assert_eq!(host.unload(id), UnloadResult::Exited);
    }
    assert!(cleanup.0.iter().all(|s| s.list().unwrap().is_empty()));
    assert!(!config.exists());
}
