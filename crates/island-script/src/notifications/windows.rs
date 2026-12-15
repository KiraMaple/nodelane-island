//! 实验性 Windows 后端：WNF 只唤醒工作线程，内容来自指定 AUMID 的 WinRT 快照。
use super::{Activation, Items, Toast, snapshot};
use std::{
    collections::BTreeMap,
    ffi::c_void,
    os::windows::fs::MetadataExt,
    path::{Component, Path, Prefix},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc::SyncSender,
    },
};
use windows::{
    Data::Xml::Dom::XmlDocument,
    UI::Notifications::{
        Management::{UserNotificationListener, UserNotificationListenerAccessStatus},
        ToastNotificationManager,
    },
    Win32::{
        Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, GetDriveTypeW},
        System::LibraryLoader::{GetModuleHandleW, GetProcAddress},
        UI::{
            Shell::{SEE_MASK_FLAG_NO_UI, SHELLEXECUTEINFOW, ShellExecuteExW},
            WindowsAndMessaging::SW_SHOWNORMAL,
        },
    },
    core::{HSTRING, PCWSTR, s, w},
};

// 普通 EXE 在无包身份时可能无法注册 NotificationChanged。按需解析，缺少导出不影响宿主启动。
const WNF_SHEL_NOTIFICATIONS: u64 = 0x0D83063EA3BC1035;
type Proc = unsafe extern "system" fn() -> isize;
type Callback = extern "system" fn(u64, u32, *const c_void, usize, *const c_void, u32) -> i32;
type Subscribe = unsafe extern "system" fn(
    *mut *mut c_void,
    u64,
    u32,
    Callback,
    usize,
    *const c_void,
    u32,
    u32,
) -> i32;
type Unsubscribe = unsafe extern "system" fn(*mut c_void) -> i32;

// 回调上下文只传编号，不传 Rust 指针。即使注销失败或回调迟到也不能触及已释放的工作线程。
static WAKES: Mutex<BTreeMap<usize, SyncSender<()>>> = Mutex::new(BTreeMap::new());

extern "system" fn changed(
    _: u64,
    _: u32,
    _: *const c_void,
    id: usize,
    _: *const c_void,
    _: u32,
) -> i32 {
    if let Ok(wakes) = WAKES.lock()
        && let Some(tx) = wakes.get(&id)
    {
        let _ = tx.try_send(());
    }
    0
}

pub(super) struct Signal {
    id: usize,
    token: *mut c_void,
    unsubscribe: Unsubscribe,
}

pub(super) fn listen(tx: SyncSender<()>) -> Option<Signal> {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    // SAFETY: ntdll 常驻；按 Windows x64 ABI 同时解析配对导出，回调是进程期函数。
    let (subscribe, unsubscribe) = unsafe {
        let dll = GetModuleHandleW(w!("ntdll.dll")).ok()?;
        let start = GetProcAddress(dll, s!("RtlSubscribeWnfStateChangeNotification"))?;
        let stop = GetProcAddress(dll, s!("RtlUnsubscribeWnfStateChangeNotification"))?;
        (
            std::mem::transmute::<Proc, Subscribe>(start),
            std::mem::transmute::<Proc, Unsubscribe>(stop),
        )
    };
    let mut token = std::ptr::null_mut();
    WAKES.lock().expect("通知信号").insert(id, tx);
    // SAFETY: 输出指针有效，回调只按编号查找发送端，不读取系统传入的缓冲区。
    if unsafe {
        subscribe(
            &mut token,
            WNF_SHEL_NOTIFICATIONS,
            0,
            changed,
            id,
            std::ptr::null(),
            0,
            0,
        )
    } != 0
    {
        WAKES.lock().expect("通知信号").remove(&id);
        return None;
    }
    Some(Signal {
        id,
        token,
        unsubscribe,
    })
}

impl Drop for Signal {
    fn drop(&mut self) {
        WAKES.lock().expect("通知信号").remove(&self.id);
        // SAFETY: 只注销本实例成功注册的令牌，不持有回调所需的锁。
        unsafe { (self.unsubscribe)(self.token) };
    }
}

fn avatar_source(xml: &XmlDocument) -> Option<String> {
    // 只取头像位或圆形图，不把消息中的插图、横幅或操作图标当成联系人。
    [
        "/toast/visual/binding/image[@placement='appLogoOverride']/@src",
        "/toast/visual/binding/image[@hint-crop='circle' or starts-with(../@template,'ToastImageAndText')]/@src",
    ].iter().find_map(|xpath| {
        let node = xml.SelectSingleNode(&HSTRING::from(*xpath)).ok()?;
        Some(node.InnerText().ok()?.to_string_lossy())
    })
}

pub(super) fn avatar(src: &str) -> Option<Vec<u8>> {
    let path = if Path::new(src).is_absolute() {
        Path::new(src).to_owned()
    } else {
        let uri = url::Url::parse(src).ok()?;
        if uri.scheme() != "file" {
            return None;
        }
        uri.to_file_path().ok()?
    };
    // 通知里的路径不可信。拒绝 UNC、设备路径、映射网络盘和经目录联接的间接访问。
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return None;
    };
    let Prefix::Disk(drive) = prefix.kind() else {
        return None;
    };
    let root = HSTRING::from(format!("{}:\\", drive as char));
    // SAFETY: 盘符构成的绝对根目录在调用期间有效，3 为 DRIVE_FIXED。
    if unsafe { GetDriveTypeW(&root) } != 3 {
        return None;
    }
    for dir in path
        .ancestors()
        .skip(1)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        if dir.symlink_metadata().ok()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return None;
        }
    }
    let bytes = crate::package::read_limited(&path, 1024 * 1024).ok()??;
    image::guess_format(&bytes).ok()?;
    Some(bytes)
}

pub(super) fn activate(uri: &str) -> bool {
    let uri = HSTRING::from(uri);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI,
        lpVerb: w!("open"),
        lpFile: PCWSTR(uri.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: 已匹配订阅入口的原始 URI 在调用期间有效，独立传给 Shell，不拼接命令行。
    unsafe { ShellExecuteExW(&mut info).is_ok() }
}

fn activation(
    xml: &XmlDocument,
    filter: &Activation,
) -> (BTreeMap<String, String>, Option<String>) {
    let mut fields = BTreeMap::new();
    // 只取整条通知的协议动作。附属按钮可能执行完全不同的操作。
    if filter.keys.is_empty() && filter.origins.is_empty() {
        return (fields, None);
    }
    let Ok(raw) = xml
        .SelectSingleNode(&HSTRING::from("/toast[@activationType='protocol']/@launch"))
        .and_then(|node| node.InnerText())
    else {
        return (fields, None);
    };
    let raw = raw.to_string_lossy();
    if !filter.keys.is_empty()
        && let Ok(uri) = url::Url::parse(&raw)
        && let Some(query) = uri.query()
    {
        for pair in query.split(['&', ';']) {
            if let Some((k, v)) = pair.split_once('=')
                && super::marker(v)
                && let Some(key) = filter.keys.iter().find(|name| name.eq_ignore_ascii_case(k))
            {
                fields.insert(key.clone(), v.to_owned());
            }
        }
    }
    // 直接匹配原文，防止路径规范化改变目标。查询串按原样交给注册的协议处理程序。
    let base = raw.split(['?', '#']).next().unwrap_or_default();
    let origin = base.strip_suffix('/').unwrap_or(base);
    // 指定了目标包的通知不能交给默认处理程序。
    let allowed = filter
        .origins
        .iter()
        .any(|name| name.eq_ignore_ascii_case(origin))
        && xml
            .SelectSingleNode(&HSTRING::from(
                "/toast/@protocolActivationTargetApplicationPfn",
            ))
            .is_err()
        && !raw.contains(['"', '\\'])
        && !raw.chars().any(|c| c.is_control() || c.is_whitespace());
    (fields, allowed.then_some(raw))
}

pub(super) fn toast(
    source: &str,
    group: String,
    tag: String,
    xml: &XmlDocument,
    filter: &Activation,
) -> windows::core::Result<Toast> {
    let nodes = xml.GetElementsByTagName(&HSTRING::from("text"))?;
    let mut texts = Vec::new();
    for j in 0..nodes.Length()? {
        texts.push(nodes.Item(j)?.InnerText()?.to_string_lossy());
    }
    let inline = "/toast/visual/binding[not(starts-with(@template,'ToastImageAndText'))]/image[not(@placement) and not(@hint-crop='circle')]";
    let (activation, launch) = activation(xml, filter);
    Ok(Toast {
        source: source.into(),
        group,
        tag,
        texts,
        avatar: avatar_source(xml),
        has_inline_image: xml.SelectSingleNode(&HSTRING::from(inline)).is_ok(),
        activation,
        launch,
    })
}

fn history(source: &str, filter: &Activation) -> windows::core::Result<Vec<Toast>> {
    let history = ToastNotificationManager::History()?.GetHistoryWithId(&HSTRING::from(source))?;
    let mut rows = Vec::new();
    for i in 0..history.Size()? {
        let entry = history.GetAt(i)?;
        rows.push(toast(
            source,
            entry.Group()?.to_string_lossy(),
            entry.Tag()?.to_string_lossy(),
            &entry.Content()?,
            filter,
        )?);
    }
    Ok(rows)
}

pub(super) fn read(source: &str, filter: &Activation) -> Result<Items, &'static str> {
    let listener = UserNotificationListener::Current().map_err(|_| "unavailable")?;
    let allowed = || match listener.GetAccessStatus() {
        Ok(UserNotificationListenerAccessStatus::Allowed) => Ok(()),
        Ok(_) => Err("denied"),
        Err(_) => Err("unavailable"),
    };
    allowed()?;
    let rows = history(source, filter);
    // 读取失败也复核：若用户刚撤销系统权限，其他来源的待发内容也应清空。
    allowed()?;
    rows.map(snapshot).map_err(|_| "unavailable")
}
