# FFI、Lua C 模块和原生线程

调用系统函数用 LuaJIT FFI。要导出可 `require` 的库，用 Lua C 模块。需要从工作线程通知插件时，再接入 `IslandApi`。

## 装配 DLL

把 DLL 和依赖放在含 `init.lua` 的插件目录中，保留相对路径。宿主在每次加载时复制 DLL 到本代影子目录，原目录可重新编译。

| 调用 | 加载位置 |
| --- | --- |
| `require "audio.meter"` | 影子目录的 `audio/meter.dll`，导出 `luaopen_audio_meter` |
| `ffi.load(island.native("audio/meter.dll"))` | 同一份 DLL，`island.native` 返回绝对路径 |
| `require "./helper"` | 以 Lua 模块搜索根解析插件自己的源码 |

`package.path` 查插件目录，`package.cpath` 只查本代影子目录。`meter.dll` 依赖的 `codec.dll` 放在同一 `audio/` 下。支持 Unicode 路径。

## LuaJIT FFI

```lua
local ffi = require "ffi"
ffi.cdef [[ uint32_t GetCurrentThreadId(void); ]]
island.log.info("插件线程", ffi.C.GetCurrentThreadId())
```

C++ DLL 用 `extern "C"` 导出函数。插件线程带 Win32 消息泵，可分发 `SetWinEventHook(WINEVENT_OUTOFCONTEXT)` 和隐藏窗口的 `WndProc`。使用 FFI 回调时：

1. 只在创建该回调的插件线程调用。自建工作线程不能调用 Lua 或 FFI 回调。
2. C 函数会同步触发 FFI 回调时，对直接调用它的 Lua 函数执行 `jit.off(caller_fn)`，避免 `bad callback`。
3. 用 `pcall` 捕获回调体错误。错误越过 C 栈帧可能终止进程。

## Lua C 模块

使用 x64、Lua 5.1 / LuaJIT 2.1 头文件和动态 UCRT（`/MD`）。构建 `island-script` 会生成 `sdk/lib/lua51.lib`。链接该导入库，运行时共用宿主的 `lua51.dll`，不要随包附带 Lua 运行库。

在模块内处理 C++ 异常。Windows x64 下，LuaJIT 把越过保护调用边界的异常转为裸错误 `C++ exception`。宿主只按解开回调包装后的完整值停代，不匹配堆栈子串；无法区分同值裸错误，也无法识别已被吞掉或改写的异常。

## 原生 ABI 2

包含 `sdk/include/island.h`。从 `island.native_api()` 取得 `IslandApi*`（lightuserdata），从 `island.native_handle()` 取得可由 Lua number 精确表示的 `uint64_t` 代次句柄。访问 ABI 2 字段前检查：

```c
if (!api || api->abi_version < 2 || api->size < sizeof(IslandApi))
    return NULL;  /* 初始化函数返回指针 */
```

### 投递与回收

1. 插件线程用 `island.on(event, fn)` 订阅，再启动工作线程。
2. 工作线程调用 `api->post(plugin, event, payload, len)`。宿主返回前复制数据。`NULL` 加零长度传 `nil`；非空指针传指定长度的字节串，可为空串。
3. 返回负数表示失败，`0` 只表示已入队。队列满时可淘汰旧事件。需要可靠取回的结果由模块保留，让插件线程读取。
4. 在 `unload` 中停止并等待所有工作线程退出，或将线程绑定在 userdata 上，由 `__gc` 在卸载 DLL 前清理。旧代句柄失效。

插件线程阻塞等待时配对调用 `busy_begin` / `busy_end`，允许嵌套。`api->log` 接受 UTF-8 消息，级别为 `ISLAND_LOG_DEBUG/INFO/WARN/ERROR`（0–3）。

[API 目录](index.md) · [加载与事件](runtime.md)
