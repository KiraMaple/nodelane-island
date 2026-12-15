# 自定义偏好页

需要按运行状态组合构件时，用 `island.preferences` 注册 `mount(ctx)`。普通编辑流程优先用[表单 SDK](forms.md)。

## 挂载

下面的按钮读取 [Header](../header.md) 中的 `low`，只刷新当前页，不写设置。

```lua
local p = island.prefs
island.preferences {
  mount = function(ctx)
    return {
      state = {},
      actions = {
        show = function(_, session)
          session:set { result = "预警阈值：" .. ctx.config.get("low") .. "%" }
        end,
      },
      view = function(s)
        local rows = { p.action { label = "查看阈值", on_click = "show" } }
        if s.result then rows[#rows + 1] = p.callout { title = s.result } end
        return p.page { tabs = {{ id = "quota", title = "配额", children = rows }} }
      end,
    }
  end,
}
```

入口顶层只登记回调。进入插件设置时，宿主在原插件线程调用 `mount`，接收 `{ state?, view, actions?, close? }`。直接打开「渠道与诊断」不会挂载设置，从设置切过去则保留当前会话。`view(state, session)` 返回 `p.page`。[预览](../publication.md)可独立发生，不依赖本会话。

## 读写与刷新

- `ctx.settings` 保持表身份；生效值变化时宿主更新该表并重建页面。也可用 `ctx.config.get(key)` 读取单项。
- `ctx.config.set(key, value)`、`ctx.config.reset(key)` 提交单项修改并返回校验后的生效值，失败抛出 Lua 错误。
- `session:set(patch)` 浅合并临时状态并立即重建快照。`view` 出错或返回非法节点时保留上次成功的页面、状态与动作。旧页不能覆盖尚未成功显示的外部改动。
- 多项编辑用 `p.subview` 保留草稿，点保存后再[一次提交](storage.md)。

## 动作身份

命名动作引用 `actions` 中的键，页面重建成功后按新页面解析。内联 `function(payload, session)` 只对当前快照有效。删除等绑定具体对象的操作用内联动作。

普通输入用稳定的容器和字段 `id`，配合命名 `on_change`，换序或改文案时保留编辑。切换对象要更换身份。凭据替换与清除只转交同名同类动作。

输入动作失效或回调报错时，宿主撤销本会话后续排队动作，避免用旧值保存。无载荷的清除也适用。

## 关闭

切换插件、关窗、重载或停用会撤销会话并释放页面和动作。用 `close(session)` 取消任务。
`ctx.session:is_open()` 在撤销时立即变为 `false`，早于排队中的 `close`。异步回执在写设置、保存凭据或启动后续任务前，先核对会话和请求身份。

[插件偏好](index.md) · [构件速查](components.md)
