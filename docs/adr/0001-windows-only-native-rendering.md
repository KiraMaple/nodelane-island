# 仅支持 Windows 11（22000+），自绘 Win32 + DirectComposition + D3D11/D2D/DirectWrite

NodeLane Island 仅面向 **Windows 11（Build 22000 及以上）**，且最核心的体验（液态融合的外形、可打断的弹簧、逐像素透明的置顶不抢焦点窗口、原生字体渲染、空闲零帧）都依赖底层控制力，所以直接用 `windows` crate 自绘：Direct2D/DirectWrite 将内容画到离屏预乘纹理，D3D11 像素着色器一次性完成 SDF 外形、阴影、内描边与内容遮罩合成，DirectComposition 提交。放弃 Windows 10 是因为合成器时钟（`DCompositionWaitForCompositorClock`）、`Segoe UI Variable` 与 `Segoe Fluent Icons` 均为 Win11 原生能力，不留降级分支可保持帧循环与排版管线单一干净。

## Considered Options

- **GPUI**：自带布局、文本与动画，但没有自定义着色器入口（做不了 metaball 外形），不是为置顶、不激活的叠加窗口设计的，API 变动频繁，且 Lua 声明式树需要再映射一层到它的元素树。
- **wgpu + vello/glyphon**：跨平台但本项目不需要跨平台；文字质量与系统回退不如 DirectWrite；透明合成同样要落到 DirectComposition。
- **WebView2 / Tauri**：内存与空闲功耗不符合“高性能”定位，动画手感受 Web 合成器约束。
- **winit**：无法干净地表达 `WS_EX_NOACTIVATE`、自定义命中测试与 `WS_EX_NOREDIRECTIONBITMAP` 的组合，最终仍要绕过它写 Win32。

## Consequences

桌面渲染和输入的 Windows 调用集中在 `island-win`，纯逻辑放在 `island-core`。独立偏好窗口使用 [GPUI](0013-gpui-preferences-window.md)，不参与桌面 Island 的帧循环。
