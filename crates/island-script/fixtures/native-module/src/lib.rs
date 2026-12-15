//! Test-only Native Module. Both Lua and FFI call through the PE import table into the sibling DLL.
use std::ffi::{c_char, c_int, c_void};
use windows::{
    Win32::System::Threading::{
        CreateThread, INFINITE, THREAD_CREATION_FLAGS, WaitForSingleObject,
    },
    core::Owned,
};

type State = *mut c_void;
type Callback = extern "C-unwind" fn(State) -> c_int;
const LUA_TNIL: c_int = 0;
const LUA_TFUNCTION: c_int = 6;

// SAFETY: The companion workspace DLL exports this exact C signature.
#[link(name = "island_native_dep", kind = "raw-dylib")]
unsafe extern "C" {
    fn fixture_dep_next() -> u32;
}

// SAFETY: These declarations match the host's x64 LuaJIT 2.1 headers and lua51.dll.
#[link(name = "lua51", kind = "raw-dylib")]
unsafe extern "C-unwind" {
    fn lua_settop(l: State, index: c_int);
    fn lua_type(l: State, index: c_int) -> c_int;
    fn lua_pushinteger(l: State, value: isize);
    fn lua_pushvalue(l: State, index: c_int);
    fn lua_pushcclosure(l: State, callback: Callback, upvalues: c_int);
    fn lua_newuserdata(l: State, size: usize) -> *mut c_void;
    fn lua_createtable(l: State, array: c_int, fields: c_int);
    fn lua_setfield(l: State, index: c_int, name: *const c_char);
    fn lua_setmetatable(l: State, index: c_int) -> c_int;
    fn lua_call(l: State, args: c_int, results: c_int);
    fn luaL_checktype(l: State, index: c_int, ty: c_int);
}

#[unsafe(no_mangle)]
extern "C" fn fixture_next() -> u32 {
    // SAFETY: The import holds the matching sibling DLL, whose counter takes no arguments.
    unsafe { fixture_dep_next() }
}

extern "C-unwind" fn next(l: State) -> c_int {
    // SAFETY: Lua supplies the current callback frame with room for one integer.
    unsafe { lua_pushinteger(l, fixture_next() as isize) };
    1
}

extern "C-unwind" fn finalize(l: State) -> c_int {
    const UPVALUE_1: c_int = -10003; // lua_upvalueindex(1) in Lua 5.1.
    let count = fixture_next();
    // SAFETY: guard installed this closure with nil or the checked callback as its upvalue.
    unsafe {
        if lua_type(l, UPVALUE_1) == LUA_TFUNCTION {
            lua_pushvalue(l, UPVALUE_1);
            lua_pushinteger(l, count as isize);
            lua_call(l, 1, 0);
        }
    }
    0
}

extern "C-unwind" fn guard(l: State) -> c_int {
    // SAFETY: lua_settop supplies nil for an omitted callback. The userdata, metatable
    // and optional callback stay rooted on this stack until the metatable is attached.
    unsafe {
        lua_settop(l, 1);
        if lua_type(l, 1) != LUA_TNIL {
            luaL_checktype(l, 1, LUA_TFUNCTION);
        }
        lua_newuserdata(l, 0);
        lua_createtable(l, 0, 1);
        lua_pushvalue(l, 1);
        lua_pushcclosure(l, finalize, 1);
        lua_setfield(l, -2, c"__gc".as_ptr());
        lua_setmetatable(l, -2);
    }
    1
}

#[unsafe(no_mangle)]
extern "C-unwind" fn luaopen_island_native_fixture(l: State) -> c_int {
    // SAFETY: require passes the calling VM. The closures use the pinned Lua 5.1 ABI.
    unsafe {
        lua_createtable(l, 0, 2);
        lua_pushcclosure(l, next, 0);
        lua_setfield(l, -2, c"next".as_ptr());
        lua_pushcclosure(l, guard, 0);
        lua_setfield(l, -2, c"guard".as_ptr());
    }
    1
}

// Explicit crash-test entry points. Never called by DllMain, require or the SDK example.
#[unsafe(no_mangle)]
#[inline(never)]
extern "C" fn fixture_av_current_thread() {
    // SAFETY: Only a disposable crash-test process invokes this entry. Windows reserves the
    // zero page. A single load faults at an instruction inside this DLL, without a Rust dereference.
    unsafe {
        std::arch::asm!("mov eax, dword ptr [{addr}]", addr = in(reg) 0usize, out("eax") _, options(nostack, readonly));
    }
}

#[unsafe(no_mangle)]
extern "C" fn fixture_av_background_thread() {
    unsafe extern "system" fn crash(_: *mut c_void) -> u32 {
        fixture_av_current_thread();
        0
    }
    // SAFETY: The thread takes no argument or Lua state. The caller stays in this test DLL
    // until the new thread faults, so it cannot return to Lua and unload the entry point.
    unsafe {
        let worker = CreateThread(None, 0, Some(crash), None, THREAD_CREATION_FLAGS(0), None)
            .expect("create crash fixture thread");
        let worker = Owned::new(worker);
        let _ = WaitForSingleObject(*worker, INFINITE);
    }
}
