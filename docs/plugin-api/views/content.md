# 文字、图标和图像

## 文字

`ui.text(content, opts?)` 接受字符串或 1–64 个连续片段。片段是字符串或 `{ text, color?, highlight? }`，按原样拼接，空格需自己写。

```lua
local ui = island.ui
local status = ui.text({ "还剩 ", { text = "3 分钟", color = "#FF9F0A", highlight = true } })
local file = ui.text("设计稿 / 冬季作品集 / 海报.pdf", {
  key = "file", style = "title", frame = { w = 168 }, truncate = "middle",
})
```

- `style`：`label`、`title`、`subtitle`、`metric`、`kpi`、`caption`。后三种使用等宽数字。
- `transition`：默认 `fade` 只绘制新文字，透明度从目标值的 72% 恢复至目标值。`numeric` 仅滚动变化的数位，`none` 直接替换同一节点的文字。保留 Key 可在迁移时平滑调整字号。
- `color`：片段默认继承整段颜色，`highlight` 在可见文字后铺同色浅底。整段共用一个字号、Key 和 Transition。局部样式使 `numeric` 回退为整段淡入；仅更新颜色或高亮时直接重绘。不要拆分 emoji 或组合字符。
- `lines`：最大行数 1–255，默认 1，受 Slot 和 `frame.h` 限制。Compact 和 Minimal 始终单行。
- `truncate`：单行省略位置 `tail`（默认）、`head` 或 `middle`。多行或含换行符时只在尾部省略。省略号沿用整段颜色、不高亮，放不下则留空。

每秒变化的读数可用 `ui.text(rate .. " MB/s", { key = "rate", style = "metric", transition = "none" })`。保留 Key；换 Key 是移除和新增。`none` 只控制当前节点的内容更新，不关闭展开、迁移或翻页。[采样图](progress.md#采样图)和[画布](canvas.md)可分别设置直切。

## 滚动正文

声明 `@min_host 0.3.0` 后，将 `ui.scroll_text(text, opts)` 直接放在 Activity 或 Transient 的 M、L 或 XL `expanded.bottom`。只有正文滚动，顶行保持固定。

```lua
local ui = island.ui
local log = ("观测点已记录，等待校准。\n"):rep(30)
local expanded = { size = "l", center = ui.text("观测记录"), bottom = ui.scroll_text(log, { key = "log" }) }
```

- `text` 是只读 UTF-8 纯文本，保留换行并自动折行。支持[通用选项](index.md#栈布局)、`style`（默认 `label`）和 `color`，不支持片段、`lines`、`truncate` 或 `transition`。禁止嵌套、用于 Alert 或与 [`ui.pager`](navigation.md#分页) 共用展开体。
- 每篇文档须有独立的字符串 `key`，在 Expanded 的内容 Slot 中唯一，不能留空、全为空白或含 NUL。当前和上一份文档分别保留阅读位置，追加文字不自动跳到末尾。收起后重置，预览从头显示。
- 未读段落按需排版，滚动条长度可能随实际行数调整。首次跳到无换行超长段落的深处时，宿主会分批完成排版。
- 正文可上下拖动，滚轮每格移动三行，到首尾不切岛。Activity 键盘导航时 `↑` / `↓` 逐行，聚焦滑块时优先调值。`PageUp` / `PageDown` 每次一屏并保留一行，最少移动一行。临时岛不抢焦点。

## 图标

`ui.symbol("Sync", { size = 16, color = "#0A84FF" })` 接受 `IslandSymbolName` 语义名或单个 Segoe Fluent Icons 字形，未知名称报错。与 `@icon`、偏好页共用符号名。

`size` 为正数字号；`badge` 指定底色，封面尺寸、圆角和默认字号随呈现变化。可点击图标放进[按钮](controls.md)，提供读屏名称。

## 图像

```lua
local cover = island.ui.image("lake.jpg", {
  key = "cover", size = 52, fit = "cover",
  fallback = "default.jpg", placeholder = "#FFFFFF1A",
})
```

`ui.image(src, opts?)` 的 `src` 与 `fallback` 接受插件内相对路径、`{ bytes = s }` 或 `{ hicon = ptr }`。构造时在插件线程用 WIC 解码拷贝，返回后即可释放 `HICON`。源未变时可复用 View。

`size` 为正数边长或 `{ w, h }`，默认取封面尺寸；`corner` 指定圆角半径。`fit` 取 `stretch`（默认拉伸）、`cover`（居中裁剪）或 `contain`（居中完整显示）。

源未就绪时传 `nil` 和 `placeholder`，就绪后用相同 Key 更新。宿主不轮询。

读取、解码、图标拷贝失败或预缩放后任一边超过 16384 像素时，尝试一次 `fallback`。仍失败则用 `placeholder`，未提供时抛错。PNG 块截断或缺少完整 `IEND` 视为失败，块内损坏以 WIC 结果为准。参数类型错误直接报错。

## 头像组

`ui.avatar_group(items, opts?)` 从左到右叠放圆形头像。成员为 `{ key?, src?, placeholder?, fallback? }`，源缺失或加载失败时默认填 `#FFFFFF1A`。

`size` 是直径（1–64 DIP，默认 22），`limit` 为显示上限（1–8，默认 4），只读取可见成员。给每位成员独立且稳定的 Key；只有组 Key 时，未命名成员按位置匹配。

[桌面 View](index.md) · [呈现模板](presentation.md)
