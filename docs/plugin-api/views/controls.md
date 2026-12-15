# 按钮和受控输入

开关、滑块、步进器和分段选择只在 Expanded 中独立交互。在 Compact、Minimal 或按钮内只显示值。可用 `color` 着色。

回调收到的是**请求值**。用 Activity 的 `set` 或 Alert、Transient 的 `update` 发布接受的结果。宿主按同一代次、同一呈现的最新快照解析 Key 或树路径，切换对象或动作时要换 Key。

```lua
local ui, act = island.ui
act = island.activity {
  state = { enabled = false },
  view = function(s)
    return {
      compact = { trailing = ui.text(s.enabled and "开" or "关") },
      expanded = { size = "s", center = ui.text("专注提醒"),
        trailing = ui.toggle(s.enabled, function(enabled)
          act:set { enabled = enabled }
        end, { key = "reminder" }) },
    }
  end,
}
```

## 按钮

`ui.button(child, on_click, opts?)` 默认在鼠标松开或键盘 Enter / Space 按下时触发 `on_click()`。`accent` 用于浅底。

- `disabled` 保留空间，`loading` 按原内容测量并显示加载标记。两者均暂停子树回调，键盘移焦跳过。仅这两种状态允许 `on_click` 为 `nil`。
- `selected` 由插件控制。三种状态默认均为 `false`。
- `accessible_name` 为非空白且不含 NUL 的字符串，默认取首个非空文本。仅含图标时请写清动作，例如「播放下一首」。

指定 `on_long_press` 或 `repeat_ms` 后，短按改到松开时触发。按住 500 ms 触发 `on_long_press`，未提供则调用 `on_click`，松手不再点击。设置 `repeat_ms`（50–60000 的整数毫秒）后，继续按住会按该间隔重复同一动作。Alert 在首次按钮动作时结束。

移出、起拖、Esc、失焦、失去捕获、翻页、隐藏、换代或目标失效会取消手势。慢插件只保留最新待处理连发，松手后丢弃。连续操作从 `act.state` 读最新值。

## 开关与滑块

`ui.toggle(value, on_change, opts?)` 要求布尔值。单击或按 Enter / Space 请求 `on_change(not value)`。目标只读或已达请求值时丢弃迟到请求。切换开关不结束 Alert。

`ui.slider(v, on_commit, opts?)` 限制在 `[0, 1]`。按下定位，宿主预览拖动，松手调用一次 `on_commit(value)`；用下一份快照确认，拒绝时回传原值。Esc、失去捕获、换代或目标消失取消拖动。

用 Tab 移焦，左 / 下减小，右 / 上增大，每步 `0.01`，值改变即提交。

## 步进器

`ui.stepper(value, on_change, opts)` 必填 `key`、`min`、`max`、`step`。Key 非空且在当前呈现内唯一。

- 四个数都须有限，`min < max`，`0 < step ≤ max - min`。值须为从 `min` 起的整步刻度或 `max`。末步可不足一步，回退时回到上一整格。
- 相邻刻度无法区分或统一小数位后超出 `i128` 时构造报错。读数保留刻度所需的小数位，使用 `numeric`。
- 推荐放在 `expanded.bottom`。内部两处间距各 10 DIP，可用宽度不超过 20 DIP 时只显示读数，不响应迟到点击。
- Tab / Shift+Tab 移焦。短按左键、Enter 或 Space，松开步进一次；按住 500 ms 后每 100 ms 一步。松开、移出或到达边界即停止，边界一侧不可聚焦。

## 分段选择

`ui.segmented(value, on_change, opts)` 接受 2–4 个连续等宽选项：

```lua
local function filter(value, on_change)
  return island.ui.segmented(value, on_change, {
    key = "task-filter",
    { key = "all", label = "全部" },
    { key = "todo", label = "待办" },
  })
end
```

组 Key 在呈现内唯一，选项 Key 在组内唯一。Key 和 `label` 都是非空字符串。`value` 必须匹配某项。`disabled` 选项保留宽度，可显示为当前值但不能选择。

单击或用 Tab、Shift+Tab、左右方向键移焦后按 Enter / Space。仅切换到其他可用项时调用 `on_change(key)`，收到新快照才移动选中底色。切换选项不结束 Alert。

[桌面 View](index.md) · [分页与短列表](navigation.md)
