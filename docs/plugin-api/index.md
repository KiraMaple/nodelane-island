# NodeLane Island 插件 API

Windows 11 x64 · LuaJIT 2.1（Lua 5.1 语义）· 内核 API 1 · 原生 ABI 2

插件声明内容和动作，用户选择显示策略，宿主负责布局和动效。

## 开始

- [写一个可运行的插件](header.md) — Header、Settings 和 Channel。
- [加载与事件](runtime.md) — 开发目录、热重载、计时器、诊断和恢复。
- [HTTP 请求](http.md) — 同步请求、异步回调和取消。
- [Windows 系统通知](notifications.md) — 按来源订阅、专属与通用适配、替换与撤回。
- [发布与预览](publication.md) — [Activity 活跃状态与按需显示](publication.md#activity)、一次提醒和[指针旁的临时岛](publication.md#transient)。

## 组织界面

- [桌面 View](views/index.md) — Slot、布局、控件、[采样图](views/progress.md#采样图)、[滚动正文](views/content.md#滚动正文)和 `island.presentation`。
- [画布指令](views/canvas.md) — 静态图形、[循环滚动](views/canvas.md#循环滚动)与[全幅背景](views/canvas.md#全幅背景)。
- [插件偏好](preferences/index.md) — [从岛上打开设置](preferences/index.md#从岛上打开设置)、静态设置、`island.forms`、自定义页面和凭据。

## 原生模块与 SDK

- [FFI、Lua C 模块和原生线程](native.md) — DLL 装配、`island.h` 和事件投递。

宿主提供全局 `island`，通过 `require` 按需加载 [island.http](http.md)、[island.presentation](views/presentation.md) 和 [island.forms](preferences/forms.md)。业务模块由插件随包提供。表单子模块和自动生成的动作名是内部实现。

请使用与目标宿主构建对应的 SDK。LuaLS 从 `sdk/lua/island.d.lua` 读取全局声明，从 `sdk/lua/island/` 读取模块签名。原生接口以 `sdk/include/island.h` 为准。
