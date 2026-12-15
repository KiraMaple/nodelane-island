use super::*;

#[test]
fn queued_authorization_reply_observes_revocation_before_lua_close() {
    let f = Fixture::new();
    let (entered, release) = (Gate::new(), Gate::new());
    plugin(
        &f,
        &r#"
        local f = require "island.forms"
        local session, finish
        local delivered, successes, cancellations = false, 0, 0
        island.on("reply", function(value)
            on_owner()
            assert(not session:is_open())
            finish(value)
            delivered = true
        end)
        local mount = f.page {
            tabs = {{ id="auth", title="授权", children={
                f.authorization { id="login", title="登录",
                    start=function(_, done)
                        finish = done
                        signal(ENTERED); wait(RELEASE)
                        return function() cancellations = cancellations + 1 end
                    end,
                    on_success=function() successes = successes + 1 end },
            }}},
            close = function()
                assert(delivered and cancellations == 1)
                mark("success:" .. successes)
            end,
        }
        island.preferences { mount = function(ctx)
            session = ctx.session
            assert(session:is_open())
            return mount(ctx)
        end }
    "#
        .replace("ENTERED", &entered.raw().to_string())
        .replace("RELEASE", &release.raw().to_string()),
    );
    let host = f.start();
    let session = open(&host);
    let initial = page(&session);
    let PrefsNode::Section { actions, .. } = initial.tabs[0].children[0].content() else {
        panic!("expected authorization controls")
    };
    assert!(session.action(actions[0].on_click.clone(), None));
    entered.wait();
    // 启动函数尚未返回取消句柄。先把回执排在 close 前，再撤销会话并放行插件线程。
    custom(&host, "reply", Some("ok"));
    drop(session);
    release.open();
    assert_eq!(marker(&host), "success:0");
}

#[test]
fn entity_reorder_and_delete_preserve_nested_toml_types() {
    fn collection(page: &PrefsPage) -> (&ActionId, &[EntityItem]) {
        let PrefsNode::Section { children, .. } = page.tabs[0].children[0].content() else {
            panic!("expected entity section")
        };
        let PrefsNode::Collection {
            on_reorder: Some(reorder),
            items,
            ..
        } = children[0].content()
        else {
            panic!("expected reorderable collection")
        };
        (reorder, items)
    }

    let f = Fixture::new();
    plugin_with_header(
        &f,
        r#"==Settings==
accounts = { type="custom", label="账号", default=[
    {id="a",tags=[],extra={},date=2026-12-14,weight=1.0,samples=[1,2.0,[],{}],children=[{id="old",date=2026-12-14}]},
    {id="b",tags={},extra=[],date="2026-12-14",weight=1,samples=[1.0,2]}
] }
==/Settings==
"#,
        r#"
        local f = require "island.forms"
        local mount = f.page {tabs={{id="main", title="账号", children={
            f.entities {key="accounts", title="账号", reorderable=true,
                editor=f.form {title="编辑", fields={f.tags("tags", "标签")}},
                item=function(v) return {title=v.id} end},
        }}}}
        island.preferences { mount=function(ctx)
            local first = ctx.settings.accounts[1]
            table.insert(first.children, 1, {id="new", date="2026-12-14"})
            first.samples[3], first.samples[4] = first.samples[4], first.samples[3]
            return mount(ctx)
        end }
    "#,
    );
    let mut router = PluginRouter::default();
    let (tx, rx) = std::sync::mpsc::channel();
    router.set_draft_writer(move |draft| {
        tx.send(draft.settings.clone()).unwrap();
        Ok(draft.settings)
    });
    let mut host = PluginHost::with_router(router).unwrap();
    let spec = discover(&f.dir).unwrap().plugins.pop().unwrap();
    let mut expected = spec.settings["accounts"].as_array().unwrap().clone();
    // 嵌套实体也按 ID 找原值；新实体的日期形字符串不能继承原位置的日期类型。
    let new_child = toml::toml! { id="new" date="2026-12-14" };
    expected[0]["children"]
        .as_array_mut()
        .unwrap()
        .insert(0, new_child.into());
    // 普通数组的数字仍按位置辨型，空容器则始终以自身标记为准。
    expected[0]["samples"].as_array_mut().unwrap().swap(2, 3);
    // SAFETY: 测试独占插件目录、脚本及可加载模块。
    unsafe { host.load(spec, None) }.unwrap();
    let session = open(&host);

    // 重排直接移动原值，删除则走 SDK 深拷贝；两次移动后旧位置给出的类型提示都相反。
    let initial = page(&session);
    let (reorder, _) = collection(&initial);
    let ids = ["b", "a"].map(|id| SettingValue::String(id.into()));
    assert!(session.action(reorder.clone(), Some(SettingValue::Array(ids.into()))));
    let reordered = page(&session);
    expected.swap(0, 1);
    assert_eq!(
        rx.try_recv().unwrap()["accounts"].as_array(),
        Some(&expected)
    );

    let (_, items) = collection(&reordered);
    assert!(session.action(items[0].on_delete.clone().unwrap(), None));
    page(&session);
    expected.remove(0);
    assert_eq!(
        rx.try_recv().unwrap()["accounts"].as_array(),
        Some(&expected)
    );
}
