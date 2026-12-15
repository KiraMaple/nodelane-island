# 分页与短列表

同一档位内翻页用 `ui.pager`。更换整个展开体或改变 `size` 时，用 Activity 的 `state` 切换 `view`，或用 [Transient](../publication.md#transient) 的 `update` 替换 `view`。

## 分页

每个 Activity 或 Transient 最多一个分页器，直接放在 Expanded 的一个 Slot 根部。提供 1–8 个有内容的 View。S 没有 `bottom`，Alert 不支持分页。同一展开体中的分页器与[滚动正文](content.md#滚动正文)互斥。

```lua
local ui = island.ui
local bottom = ui.pager {
  key = "transfer",
  ui.progress(0.64, { key = "progress" }),
  ui.text("已下载 64 MB / 100 MB", { key = "summary" }),
}
```

宿主预排所有页，右侧显示页码。仅当前页可交互。翻页不调用 Lua，也不改变 Presentation。迁移元素放在固定 Slot，分页内容不迁移。

- 向下滚动或向上拖动进入下一页，反向回上一页，首尾不循环。滑块上起拖始终调值，普通按钮上起拖只翻页。Esc 或失去捕获取消拖动。
- Activity 键盘导航用 PageUp / PageDown，未聚焦滑块时也可用上下键。临时岛不接管键盘，使用滚轮或拖动翻页，按 Esc 会关闭临时岛。
- 页根用独立 `key`，重排时跟随当前 Key，否则按位置。删除当前页后选原位置或末页。更换分页器 Key、重载或收起再展开默认从第一页开始。

自行管理页码时用 `ui.page_indicator(page, count, opts?)`。两项都是整数，`1 ≤ page ≤ count ≤ 8`，单页不占空间。

### 从 Compact 直达某一页

可选的 `open_from` 将 Compact 图元的显式 Key 映射到页根 Key。两端均为不含 NUL 的非空白字符串。单击展开时由宿主直接定位，之后仍可正常翻页；采样刷新不会把用户带回首显页。未命中映射、找不到目标页或键盘展开时从第一页开始。按钮优先处理点击，拖动仍按原手势处理。

```lua
local compact = ui.hstack {
  ui.ring(0.42, { key = "send" }),
  ui.text("42%", { key = "pct", transition = "none" }),
}
local bottom = ui.pager {
  key = "details", open_from = { send = "upload", pct = "upload" },
  ui.text("概览", { key = "summary" }),
  ui.text("上传详情", { key = "upload" }),
}
```

把上例的 `compact` 放在 `compact.leading`、`bottom` 放在 `expanded.bottom`。给图元和页根使用不同的 Key，点击来源不需要包在按钮中。

## 短列表

`ui.list` 只能直接放在 `expanded.bottom`，或作为其中分页器的一整页。M 一行，L / XL 一至两行。按声明档位校验，空列表、超额、嵌套或放错 Slot 会报错。

```lua
local tasks = island.ui.list {
  key = "tasks",
  { key = "read", title = "阅读", icon = "Clock", trailing = "15 分钟" },
  { key = "music", title = "练琴", icon = "Music", trailing = "已完成" },
}
```

列表和每项都要指定 `key`。项从 1 连续排列，Key 在列表内唯一，跨页或重排时跟随对象和操作。

每项必填 `title`，可附 `subtitle`、`icon`、`trailing` 和 `on_click`。文字为非空单行；窄屏优先保留标题。标题和状态用 `fade`，含 ASCII 数字的读数用 `numeric`。

省略回调即只读。整行点击沿用[按钮](controls.md)的键盘操作，按列表和项的 Key 找最新回调。移除或改为只读后旧点击失效。

[桌面 View](index.md)
