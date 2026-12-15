# 宿主拥有全部动画，插件只声明状态

插件为 Activity、Alert 和 Transient 提交声明式 **View** 快照，显式选择 Key 与内容过渡种类。尺寸形变、Blob 融合分离、内容迁移和替换都由宿主在 UI 线程上用弹簧驱动。新目标随时可以打断过渡并从当前速度续接，UI 无需等待插件线程。

## Considered Options

- **插件逐帧驱动动画**（给插件一个 `on_frame`）：跨线程往返导致掉帧，动效风格无法统一。
- **DirectComposition 动画**：在 DWM 线程运行、不受应用卡顿影响，但基于曲线、打断时无法保持速度连续，也不能驱动 SDF 外形参数。

## Consequences

`ui.canvas` 在插件线程记录一次绘制指令，可声明[单轴循环滚动](../plugin-api/views/canvas.md#循环滚动)。宿主按合成帧时钟平移整幅图并回卷裁剪。图元本身保持不变，因此绘制无需逐帧进入 Lua，也无需插件计时器。不可见、预览和降低动态效果时停止循环重绘。

宿主按展开体实时轮廓裁剪[全幅背景](../plugin-api/views/canvas.md#全幅背景)，并直接处理[滚动正文](../plugin-api/views/content.md#滚动正文)的排版和输入。插件无需跟踪窗口几何或滚动位置。
