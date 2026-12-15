# 进度、仪表与采样图

这些 View 只读，可用 `color` 覆盖默认强调色。需要用户调值时用[滑块](controls.md)。

## 加载与进度条

```lua
local ui = island.ui
local waiting = ui.spinner { key = "download", size = 22 }
local ready = ui.ring(0.42, { key = "download" })
local buffered = ui.progress(0.42, { buffer = 0.73, segments = 5 })
```

读数未知时声明一次 `ui.spinner(opts?)`，`size` 为正数直径，默认 22 DIP。拿到读数后可用同一 Key 换成 `ui.ring`。宿主驱动动效，不需插件计时器。

`ui.progress(v, opts?)` 接受有限数，限制在 `[0, 1]`。

- `track` 默认 `#FFFFFF1A`。`buffer` 是缓冲终点，限制在 `[v, 1]`。
- `segments` 为 1–64 的整数，默认 1，段内连续填充。
- `indeterminate = true` 时仍传有限数 `v`，忽略完成度和缓冲。宿主在可见时驱动短条往返。降低动态效果和预览时短条居中静止，加载环显示静态弧。

## 环与仪表

`ui.ring(v, opts?)` 走 360°，`ui.gauge(v, opts?)` 走 270°，默认在底部留开口。`v` 为有限数，限制在 `[0, 1]`。

| 选项 | 规则 |
| --- | --- |
| `frame` | 默认 22 × 22 DIP，非正方形取短边居中 |
| `width` | 正数 DIP，最大为实际半径。默认直径的 1/11，限制在 2–4 DIP |
| `start_angle` | 从正上方顺时针量取，允许负数和多圈。环默认 0°；仪表顺时针 225°，逆时针 135° |
| `direction` | `clockwise`（默认）或 `counterclockwise`，显式指定起点后仅改变增长方向 |
| `segments` | 1–60 的整数，默认 1。分段后段内连续 |
| `cap` | `flat`（默认）或 `round`。圆头只适用于连续轨道，半径为环宽的一半。零值不画前景，满值环闭合，仪表保留 90° 开口 |
| `center` | 居中叠放的 View，不撑大环 |

```lua
local ui = island.ui
local load = ui.gauge(0.64, {
  key = "load", frame = { w = 56, h = 56 }, width = 5, cap = "round",
  center = ui.text("64%", { style = "metric", transition = "numeric" }),
})
```

同心多环用 `ui.zstack` 叠放。每圈独立使用稳定 Key，宿主分别续接读数。迁移时省略 `width` 可让线宽跟随直径。

## 采样图

| 调用 | 显示 |
| --- | --- |
| `ui.waveform(samples, opts?)` | 居中波形。`progress` 是已播放比例，默认 1，未播放部分变暗 |
| `ui.equalizer(levels, opts?)` | 底部对齐的圆头频谱柱，每个频带一个读数 |
| `ui.sparkline(values, opts?)` | 左到右的趋势线，右侧圆点标出最新读数 |

数组从 1 开始、连续 2–128 项。各项与 `progress` 都要先归一化为 `[0, 1]` 内的有限数。Key、类型和点数一致时默认逐点平滑过渡，降低动态效果或更改点数时淡换。重复提交相同读数不会重启过渡。

实时趋势线每次向左移一格，同一下标代表的时刻也随之改变。声明 `@min_host 0.4.0` 后，上述三种采样图都可指定 `transition = "none"`。保留 Key 和图形类型，宿主直接显示最新采样和波形进度，不做形变或淡换，展开和翻页照常。

```lua
local trend = island.ui.sparkline({ 0.2, 0.8, 0.3 }, { key = "rate", transition = "none" })
```

[桌面 View](index.md) · [画布指令](canvas.md)
