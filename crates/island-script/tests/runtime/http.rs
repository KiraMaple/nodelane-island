use super::support::{Fixture, Gate, next};
use island_core::{activity::HostCommand, prefs::ActionId};
use island_script::{PluginHost, PrefsUpdate, UnloadResult};
use std::{
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};

const OK: &[u8] = b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok";
const PARTIAL: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\nx";

fn loopback() -> TcpListener {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    server
}

fn plugin(f: &Fixture, id: &str, script: &str) -> TcpListener {
    let server = loopback();
    let addr = server.local_addr().unwrap();
    let source = format!(
        r#"
        local http, url = require "island.http", "http://{addr}"
        local ffi = require "ffi"
        ffi.cdef [[unsigned long GetCurrentThreadId(void);
                   unsigned long WaitForSingleObject(void*, unsigned long);]]
        local function wait(h) assert(ffi.C.WaitForSingleObject(ffi.cast("void*", h), 5000) == 0) end
        local owner = ffi.C.GetCurrentThreadId()
        local function mark(id)
            assert(ffi.C.GetCurrentThreadId() == owner)
            island.activity {{id=id}}
        end
        {script}
    "#
    );
    f.plugin(id, &source);
    server
}

fn start(script: &str) -> (Fixture, PluginHost, TcpListener) {
    let f = Fixture::new();
    let server = plugin(&f, "test", script);
    let host = f.start();
    (f, host, server)
}

fn expect(host: &PluginHost, id: &str) {
    let cmd = next(host);
    assert!(
        matches!(&cmd, HostCommand::Upsert(a) if &*a.id.id == id),
        "{cmd:?}"
    );
}

// 插件启动或请求失败时，服务端也必须有界退出。
fn accept(server: &TcpListener) -> TcpStream {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match server.accept() {
            Ok((s, _)) => {
                s.set_nonblocking(false).unwrap();
                s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
                return s;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("waiting for loopback request: {e}"),
        }
    }
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    let mut values = head.lines().filter_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.eq_ignore_ascii_case(name).then(|| v.trim())
    });
    let value = values.next();
    assert!(values.next().is_none(), "重复请求头 {name}");
    value
}

fn request(server: &TcpListener, line: &str, body: &[u8]) -> (TcpStream, String) {
    let s = accept(server);
    let mut input = BufReader::new(&s);
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        assert_ne!(input.read_line(&mut head).unwrap(), 0);
    }
    assert!(head.starts_with(&format!("{line} HTTP/")), "{head}");
    let len = header(&head, "Content-Length").map_or(0, |v| v.parse::<usize>().unwrap());
    assert_eq!(len, body.len());
    if header(&head, "Expect") == Some("100-continue") {
        (&s).write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
    }
    let mut bytes = vec![0; len];
    input.read_exact(&mut bytes).unwrap();
    assert!(bytes == body, "请求体不符：{len} 字节");
    (s, head)
}

fn get(server: &TcpListener) -> TcpStream {
    request(server, "GET /", b"").0
}

fn disconnected(mut peer: TcpStream) {
    match peer.read(&mut [0]).map_err(|e| e.kind()) {
        Ok(0) | Err(ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted) => (),
        other => panic!("request still open: {other:?}"),
    }
}

#[test]
fn invalid_arguments_schemes_and_userinfo_never_connect() {
    let (_f, host, server) = start(
        r#"
        assert(not pcall(http.post, url, false, {proxy=""}))
        assert(not pcall(http.get, url, {proxy="", timeout_ms="100"}))
        assert(not pcall(http.request, {proxy="", url=42}))
        assert(not pcall(http.request_async, {proxy="", url=url}, true))
        for _, opts in ipairs({{url=url, method="bad method"}, {url=url, timeout_ms=-1},
                               {url=url, connect_timeout_ms=-1}, {url=url, max_redirects=-1},
                               {url=url, headers={x=23}}, {url=url, headers={x="bad\r\nvalue"}}}) do
            opts.proxy = ""
            assert(not pcall(http.request_async, opts, error))
        end
        local function rejected(target)
            local ok, value, err = pcall(http.get, target, {proxy="", timeout_ms=300})
            assert(not ok or (value == nil and type(err) == "string" and err ~= "timeout"))
        end
        rejected(url:gsub("^http", "ftp"))
        rejected(url:gsub("^http://", "http://demo:secret@"))
        mark("validated")
    "#,
    );
    expect(&host, "validated");
    assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[test]
fn binary_requests_keep_http_errors_headers_and_ordered_cookies() {
    let (_f, host, server) = start(
        r#"
        local opts = {proxy="", headers={["X-Island"]="SDK"}}
        local function check(r, err)
            assert(r and not err and r.status == 418 and r.body == "\0\255!")
            assert(r.headers["x-reply"] == "Yes" and r.headers["set-cookie"] == "sid=b; Path=/")
            assert(#r.set_cookies == 2 and r.set_cookies[2] == r.headers["set-cookie"])
            assert(r.set_cookies[1] == "sid=a; Expires=Tue, 19 Jan 2038 03:14:07 GMT; HttpOnly")
        end
        check(http.get(url .. "?q=1#local", opts))
        check(http.post(url, "\0\255test", opts))
        opts.url, opts.method, opts.body = url, "PATCH", "\0\255test"
        opts.headers["user-agent"] = "Probe/1"
        check(http.request(opts))
        local cancel = assert(http.request_async(opts, function(...)
            assert(select('#', ...) == 2)
            check(...)
            mark("binary")
        end))
        assert(type(cancel) == "function")
        opts.body = "changed"
        collectgarbage()
    "#,
    );
    let binary = b"\0\xfftest".as_slice();
    for (line, body, ua) in [
        ("GET /?q=1", b"".as_slice(), "NodeLane Island"),
        ("POST /", binary, "NodeLane Island"),
        ("PATCH /", binary, "Probe/1"),
        ("PATCH /", binary, "Probe/1"),
    ] {
        let (mut s, headers) = request(&server, line, body);
        assert_eq!(header(&headers, "X-Island"), Some("SDK"));
        assert_eq!(header(&headers, "User-Agent"), Some(ua));
        s.write_all(
            b"HTTP/1.1 418 Test\r\nConnection: close\r\nX-Reply: old\r\nX-Reply: Yes\r\n\
            Set-Cookie: sid=a; Expires=Tue, 19 Jan 2038 03:14:07 GMT; HttpOnly\r\n\
            set-cookie: sid=b; Path=/\r\nContent-Length: 3\r\n\r\n\0\xff!",
        )
        .unwrap();
    }
    expect(&host, "binary");
}

#[test]
fn redirects_require_opt_in_and_303_returns_the_final_get_response() {
    let target = loopback();
    let location = format!("http://{}/other", target.local_addr().unwrap());
    let (_f, host, server) = start(&r#"
        local final = assert(http.post(url .. "/start", "demo", {
            proxy="", follow_redirects=true, max_redirects=1, connect_timeout_ms=0
        }))
        assert(final.status == 200 and final.body == "ok")
        assert(not final.headers.location and final.headers["content-length"] == "2")
        local opts = {url=url, proxy="", method="POST", body="secret", timeout_ms=1500,
                      headers={Authorization="Bearer demo", ["X-Api-Key"]="demo", Cookie="id=demo"}}
        local r = assert(http.request(opts))
        assert(r.status == 307 and r.headers.location == "/local")
        assert(http.request_async(opts, function(r, err)
            assert(r and not err and r.status == 307 and r.headers.location == "TARGET" and r.body == "moved")
            mark("redirect")
        end))
    "#.replace("TARGET", &location));
    let (mut first, _) = request(&server, "POST /start", b"demo");
    first.write_all(b"HTTP/1.1 303 See Other\r\nLocation: /final\r\nConnection: close\r\nContent-Length: 3\r\n\r\nold").unwrap();
    request(&server, "GET /final", b"").0.write_all(OK).unwrap();
    for to in ["/local", &location] {
        let (mut s, headers) = request(&server, "POST /", b"secret");
        assert_eq!(header(&headers, "Authorization"), Some("Bearer demo"));
        assert_eq!(header(&headers, "X-Api-Key"), Some("demo"));
        assert_eq!(header(&headers, "Cookie"), Some("id=demo"));
        write!(s, "HTTP/1.1 307 Redirect\r\nLocation: {to}\r\nConnection: close\r\nContent-Length: 5\r\n\r\nmoved").unwrap();
    }
    expect(&host, "redirect");
    assert_eq!(target.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[test]
fn proxy_routes_and_credentials_are_request_local() {
    const CHILD: &str = "ISLAND_TEST_LUA_HTTP_PORTS";
    if let Ok(ports) = std::env::var(CHILD) {
        let (origin, custom) = ports.split_once(':').unwrap();
        let addr = |port: &str| format!("127.0.0.1:{}", port.parse::<u16>().unwrap());
        let f = Fixture::new();
        f.plugin(
            "test",
            &r#"
            local http, url, proxy = require "island.http", "http://ORIGIN", "http://CUSTOM"
            local r, err = http.request {
                url="https://ORIGIN/private", proxy=proxy, no_proxy="",
                proxy_username="user", proxy_password="pass",
                headers={Authorization="Bearer demo", Cookie="id=demo", ["X-Api-Key"]="demo"}
            }
            assert(r == nil and type(err) == "string")
            assert(http.post(url .. "/direct", "", {proxy="", no_proxy=""}).body == "ok")
            assert(http.get(url .. "/env", {no_proxy=""}).body == "ok")
            assert(http.get(url .. "/bypass", {proxy=proxy}).body == "ok")
            assert(http.request_async({url=url .. "/custom", proxy=proxy, no_proxy=""}, function(r)
                island.activity {id=r.body}
            end))
        "#
            .replace("ORIGIN", &addr(origin))
            .replace("CUSTOM", &addr(custom)),
        );
        expect(&f.start(), "ok");
        return;
    }

    // 只覆盖子进程的代理环境；源站和两种代理都由本测试监听。
    let (origin, configured, custom) = (loopback(), loopback(), loopback());
    let addr = origin.local_addr().unwrap();
    let proxy = format!("http://{}", configured.local_addr().unwrap());
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", thread::current().name().unwrap()])
        .env(
            CHILD,
            format!("{}:{}", addr.port(), custom.local_addr().unwrap().port()),
        )
        .env("http_proxy", &proxy)
        .env("https_proxy", &proxy)
        .env("ALL_PROXY", &proxy)
        .env("NO_PROXY", "127.0.0.1")
        .spawn()
        .unwrap();

    // 在 TLS 握手前拒绝隧道，CONNECT 只应携带代理凭据。
    let (mut tunnel, head) = request(&custom, &format!("CONNECT {addr}"), b"");
    assert_eq!(
        header(&head, "Proxy-Authorization"),
        Some("Basic dXNlcjpwYXNz")
    );
    for name in ["Authorization", "Cookie", "X-Api-Key"] {
        assert!(header(&head, name).is_none(), "{name}");
    }
    tunnel
        .write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
        .unwrap();
    drop(tunnel);
    for (server, line) in [
        (&origin, "POST /direct"),
        (&configured, &format!("GET http://{addr}/env")),
        (&origin, "GET /bypass"),
        (&custom, &format!("GET http://{addr}/custom")),
    ] {
        let (mut peer, head) = request(server, line, b"");
        assert!(header(&head, "Proxy-Authorization").is_none());
        peer.write_all(OK).unwrap();
    }
    assert!(child.wait().unwrap().success());
}

#[test]
fn transport_failure_and_deadlines_before_and_during_the_body() {
    let (_f, host, server) = start(
        r#"
        local r, err = http.get(url:gsub("^http", "https"), {proxy="", timeout_ms=2000})
        assert(r == nil and type(err) == "string" and #err > 0 and err ~= "timeout")
        r, err = http.get(url, {proxy="", timeout_ms=300})
        assert(r == nil and err == "timeout")
        assert(http.request_async({url=url, proxy="", timeout_ms=300}, function(...)
            local reply, reason = ...
            assert(select('#', ...) == 2 and reply == nil and reason == "timeout")
            mark("timeout")
        end))
    "#,
    );
    // 只接收本地 TLS 握手前缀就断开，避免依赖证书、DNS 或公网。
    let mut prefix = [0; 2];
    accept(&server).read_exact(&mut prefix).unwrap();
    assert_eq!(prefix, [0x16, 3]);
    disconnected(get(&server));
    let mut body = get(&server);
    body.write_all(PARTIAL).unwrap();
    disconnected(body);
    expect(&host, "timeout");
}

#[test]
fn sync_and_async_round_trip_large_binary_bodies() {
    let (_f, host, server) = start(
        r#"
        local body = string.rep("x", 8 * 1024 * 1024) .. "\255"
        local function check(r, err)
            assert(not err and r.status == 503 and r.body == body)
        end
        check(http.post(url, body, {proxy=""}))
        assert(http.request_async({url=url, proxy="", method="POST", body=body}, function(...)
            check(...)
            mark("complete")
        end))
    "#,
    );
    let mut bytes = vec![b'x'; 8 * 1024 * 1024];
    bytes.push(0xff);
    for _ in 0..2 {
        let (mut peer, _) = request(&server, "POST /", &bytes);
        peer.write_all(b"HTTP/1.1 503 Busy\r\nConnection: close\r\n\r\n")
            .unwrap();
        peer.write_all(&bytes).unwrap();
    }
    expect(&host, "complete");
}

#[test]
fn concurrent_requests_allow_sync_calls_reentry_and_isolate_callback_errors() {
    let f = Fixture::new();
    let script = r#"
        local seen, count = {}, 0
        local function start(i)
            return http.request_async({url=url, proxy=""}, function(r)
                assert(r.body == "ok" and not seen[i])
                seen[i], count = true, count + 1
                if count == 1 then
                    assert(start(10))
                    error("private-text")
                elseif count == 10 then mark("recovered") end
            end)
        end
        for i=1,9 do assert(start(i)) end
        mark("pending")
        assert(http.get(url, {proxy=""}).body == "ok")
    "#;
    let server = plugin(&f, "many", script);
    let other = plugin(
        &f,
        "other",
        r#"
        assert(http.request_async({url=url, proxy=""}, function(r) mark(r.body) end))
    "#,
    );
    let host = f.start();
    expect(&host, "pending");
    // 首个 VM 尚未收到响应，另一个 VM 仍能独立完成请求。
    get(&other).write_all(OK).unwrap();
    expect(&host, "ok");
    // 九个异步请求、一个同步请求和回调中的重入请求，按到达顺序应答。
    for _ in 0..11 {
        get(&server).write_all(OK).unwrap();
    }
    let mut cmd = next(&host);
    if let HostCommand::Alert(a) = cmd {
        assert!(!format!("{a:?}").contains("private-text"));
        cmd = next(&host);
    }
    assert!(matches!(cmd, HostCommand::Upsert(a) if &*a.id.id == "recovered"));
    let info = host.diagnostics();
    let log = &info
        .plugins
        .iter()
        .find(|p| p.spec.id == "many")
        .unwrap()
        .recent_log;
    assert!(!log.is_empty());
    assert!(log.iter().all(|e| !e.message.contains("private-text")));
}

#[test]
fn cancel_aborts_io_and_discards_completed_results_without_cancelling_retry() {
    let gate = Gate::new();
    let (_f, host, server) = start(
        &r#"
        local opts = {url=url, proxy="", timeout_ms=30000}
        local function stale() mark("stale") end
        local early = assert(http.request_async(opts, stale))
        wait(GATE)
        early(); early()
        local late = assert(http.request_async(opts, stale))
        wait(GATE)
        late()
        assert(http.request_async(opts, function(r) assert(r.body == "ok"); mark("retry") end))
        late(); early()
    "#
        .replace("GATE", &gate.raw().to_string()),
    );
    let slow = get(&server);
    gate.open();
    disconnected(slow);
    // 顶层脚本还未返回，客户端已读完并关闭连接，回调仍待分发。
    let mut queued = get(&server);
    queued
        .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
        .unwrap();
    disconnected(queued);
    gate.open();
    get(&server).write_all(OK).unwrap();
    expect(&host, "retry");
}

#[test]
fn preferences_remain_responsive_and_cancel_on_close() {
    let (_f, host, server) = start(
        r#"
        local p, calls = island.prefs, 0
        island.preferences {mount=function()
            local cancel
            return {actions={
                run=function(_, session)
                    session:set {title="waiting"}
                    cancel = assert(http.request_async({url=url, proxy="", timeout_ms=30000}, function(r)
                        calls = calls + 1
                        session:set {title=r.body}
                        mark("done")
                    end))
                end,
                probe=function() mark("calls-" .. calls) end,
            }, close=function() cancel(); mark("closed-" .. calls) end,
            view=function(s)
                return p.page {tabs={{id="main", title=s.title or "ready", children={
                    p.action {label="run", on_click="run"}, p.action {label="probe", on_click="probe"}
                }}}}
            end}
        end}
    "#,
    );
    let session = host.router().open_preferences("test").unwrap().unwrap();
    let action = |name: &str| assert!(session.action(ActionId::Named(name.into()), None));
    let title = |text: &str| {
        assert!(
            matches!(session.try_take(), Some(PrefsUpdate::Page(p)) if p.tabs[0].title == text)
        );
    };
    action("run");
    let mut first = get(&server);
    // 等插件线程处理后续动作，避免把 TCP 建连当成页面发布完成的信号。
    action("probe");
    expect(&host, "calls-0");
    title("waiting");
    first.write_all(OK).unwrap();
    expect(&host, "done");
    title("ok");
    action("run");
    let mut slow = get(&server);
    slow.write_all(PARTIAL).unwrap();
    drop(session);
    disconnected(slow);
    expect(&host, "closed-1");
}

#[test]
fn reload_and_unload_exit_while_the_peer_is_still_waiting() {
    let (_f, mut host, server) = start(
        r#"
        local opts = {url=url, proxy="", timeout_ms=0}
        assert(http.request_async(opts, function(r)
            assert(http.request_async(opts, function() mark("stale") end))
            mark(r.body)
            http.get(url, opts)
        end))
    "#,
    );
    let old = get(&server);
    let spec = host.plugins()[0].clone();
    // SAFETY: 新代次只运行夹具在临时目录中写入的同一份脚本。
    assert_eq!(
        unsafe { host.reload(spec, None) }.unwrap(),
        UnloadResult::Exited
    );
    disconnected(old);
    get(&server).write_all(OK).unwrap();
    expect(&host, "ok");
    // 同步和异步请求均未设总时限，卸载必须主动解除等待。
    let slow = [get(&server), get(&server)];
    assert_eq!(host.unload("test"), UnloadResult::Exited);
    for peer in slow {
        disconnected(peer);
    }
}

#[test]
fn failed_startup_retires_outstanding_requests() {
    let gate = Gate::new();
    let (_f, mut host, server) = start(
        &r#"
        assert(http.request_async({url=url, proxy="", timeout_ms=30000}, function() mark("stale") end))
        wait(GATE)
        error("startup failed")
    "#
        .replace("GATE", &gate.raw().to_string()),
    );
    let slow = get(&server);
    gate.open();
    assert!(matches!(next(&host), HostCommand::Alert(_)));
    disconnected(slow);
    assert_eq!(host.unload("test"), UnloadResult::Exited);
}
