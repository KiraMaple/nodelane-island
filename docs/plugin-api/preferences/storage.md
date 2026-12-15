# 保存与凭据

配置只存凭据槽名。不要把凭据字节放进页面、预览、日志或错误文本。

## 读写本机凭据

`ctx.secrets` 和 `island.secrets` 访问同一 Windows 凭据库。先在 Header 的 `==Settings==` 中声明 `api_key = { type = "secret_ref", label = "API 密钥", default = "" }`。空串表示用设置键名作为槽名：

```lua
local slot = island.settings.api_key
local key = island.secrets.get(slot ~= "" and slot or "api_key")
```

| 方法 | 结果 |
| --- | --- |
| `get(slot)` | 原始字节串，槽不存在返回 `nil` |
| `set(slot, value)` | 写入或替换，最多 2560 字节 |
| `has(slot)` | 是否存在 |
| `delete(slot)` | 是否删除了现有槽 |
| `list()` | 按名称排序的本插件槽名数组 |

目标名为 `<来源>:<plugin_id>:<slot>`。开发源码按入口绝对路径隔离；受管包按签名公钥指纹隔离，同签名跨源可用，换签后不能读取旧槽。普通设置和渠道策略仍按插件 ID 保存。凭据隔离只防误用，不构成沙箱。

调用失败抛出 Lua 错误。开始卸载后，旧代不能再访问凭据，含 `unload` 回调。宿主只用固定摘要报告凭据库、`p.secret` 替换及清除回调和它们同步触发的视图错误。

## 保存一份草稿

[表单 SDK](forms.md) 会完成下列步骤。手写 `p.subview` 时：

1. 在会话内保留输入。用 `p.text`、`p.secret` 等构件，不能在子视图内嵌套立即写入的 `p.setting` 或 `p.settings_section`。
2. 同一草稿复用 `on_close` 的动作名或函数对象，取消按钮也复用它。切换编辑对象时换身份。取消和测试连接不写入。
3. 首次展示时记录基线，热更新不重置。保存时同一键已被修改会报错，需取消后重新编辑。
4. 点击保存后调用一次 `ctx.config.commit { settings = patch, secrets = changes }`。新实体和新槽分别用 `ctx.new_id()` 分配 ID，编辑和删除沿用原槽。

`settings` 是非空的已声明键补丁。可选的 `secrets` 以槽名为键，字节串替换、`false` 清除、省略则保留。清除必须同时移除全部引用；`f.secret` 清除后把设置值写为 `false`，避免恢复默认槽。

宿主在后台校验整批修改、写凭据、原子替换 `config.toml`。成功更新 `ctx.settings`，无返回值。失败抛错并逆序回滚已改凭据，草稿可保留重试。凭据库与文件系统不共享崩溃事务，回滚失败单独报告。

## 删除与撤销

用绑定当前实体的内联 `on_delete` 提交移除该实体后的 `settings`。用 `remove = { title = "工作账号", slots = { "account.1" } }` 代替 `secrets`，无凭据时传 `slots = {}`。

列表立即更新，5 秒内可撤销。撤销只恢复本次修改的键，拒绝覆盖后续更改。到期后，即使关窗也会清理未重写且未被内存或磁盘设置引用的槽。配置不可读时等恢复后再试；正常退出后下次启动继续清理。

## `custom` 的合并规则

表递归继承默认值，数组整体替换。实体按唯一非空字符串 `id` 匹配原有日期、整数和浮点类型，普通数组按位置匹配。

空容器通过元表保留类型。手写时 `setmetatable({}, { __island_array = true })` 表示 `[]`，改为 `false` 表示 `{}`。表单 SDK 已处理空实体列表、标签和多选。

[插件偏好](index.md) · [自定义页面](session.md)
