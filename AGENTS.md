# 开发约束

- 一个 worktree 只做一个任务。提交前按任务核对 `git diff --cached --numstat` 和补丁。应净减的任务须实际净减相关源码，清除旧实现、调用、依赖、测试夹具和文档残留；不得用无关删行抵数。
- 代码、注释和提交使用 [统一术语](GLOSSARY.md)。替换技术决策须更新 [ADR](docs/adr/) 并删除失效条目；视觉和动效参数以 [设计规范](docs/design/) 为准。
- 仅支持 Windows 11 x64（Build 22000+）。`island-win`、`island-script` 互不依赖；`island-core` 零依赖、禁 `unsafe`，坐标用 `f32` DIP，仅绘制入口换算 DPI。
- 系统 API 用 `windows`。`unsafe` 仅限上述两个平台层的 FFI 边界，逐块注明 `// SAFETY:`。库用 `thiserror`，二进制用 `anyhow`，`expect` 仅用于不变量。
- UI 线程只消费快照，不执行 Lua、阻塞 I/O 或等待插件。逐帧零堆分配、零日志格式化；宿主用可打断的解析弹簧驱动动效，静止零帧零唤醒。新增依赖或定时等待须在提交中说明必要性。
- 每插件独占 LuaJIT VM 和消息泵线程。跨线程只经有界合并的 `PluginEvent`（原生用 `IslandApi::post`）；卡死代次只放弃，禁止强杀或跨线程关闭 VM。
- 动态链接 `lua51.dll`（`/MD`，禁 `vendored`）。改 Lua API 同步 [声明](sdk/lua/island.d.lua)、[文档和示例](docs/plugin-api/index.md)；[C ABI](sdk/include/island.h) 只追加字段并递增版本。
- 宿主独立构建、测试、发行，禁止业务、作者或签名身份特判。插件受信任，DLL 随包隔离；统一验签、自动检查、逐项手动更新，安装记录原子替换后生效。
- 交付前报告 [检查结果](README.md#本地开发与-ci) 并由独立 QA 复核。渲染改动附前后截图并交设计验收；帧循环改动附帧统计；运行时改动须有异常恢复联测。
