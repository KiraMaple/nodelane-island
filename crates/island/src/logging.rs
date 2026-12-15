use std::{
    fmt::{self, Write as _},
    fs::{self, File},
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    thread::{self, JoinHandle},
    time::SystemTime,
};
use tracing::{
    Event, Level, Metadata, Subscriber,
    field::{Field, Visit},
    span::{Attributes, Id, Record},
};

struct SubscriberLog(SyncSender<Option<String>>);
struct Fields(String);

// 磁盘日志可降级，插件各自的内存诊断仍由运行时保留。
static FAILED: AtomicBool = AtomicBool::new(false);
const FILE_LIMIT: u64 = 4 * 1024 * 1024;

impl fmt::Write for Fields {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        // 同时限制队列内每条记录的字节数，截断不拆 UTF-8 码点。
        let left = (16 * 1024usize).saturating_sub(self.0.len());
        self.0.push_str(&s[..s.floor_char_boundary(left)]);
        if s.len() > left {
            return Err(fmt::Error);
        }
        Ok(())
    }
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let _ = write!(self, " {}={value:?}", field.name());
    }
}

impl Subscriber for SubscriberLog {
    fn enabled(&self, meta: &Metadata<'_>) -> bool {
        meta.is_event() && *meta.level() <= Level::DEBUG && !Log::failed()
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        let mut fields = Fields(format!(
            "{}.{:03} {} {}",
            now.as_secs(),
            now.subsec_millis(),
            event.metadata().level(),
            event.metadata().target()
        ));
        event.record(&mut fields);
        fields.0.push('\n');
        let _ = self.0.try_send(Some(fields.0));
    }
}

pub(crate) struct Log {
    queue: SyncSender<Option<String>>,
    writer: JoinHandle<()>,
}

impl Log {
    pub fn failed() -> bool {
        FAILED.load(Ordering::Acquire)
    }

    pub fn start(notify: impl FnOnce() + Send + 'static) -> Option<Self> {
        let (queue, rx) = mpsc::sync_channel(512);
        let Ok(writer) = thread::Builder::new()
            .name("Island log".into())
            .spawn(move || {
                let dir = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
                if dir.is_none_or(|dir| write_log(&dir.join("Island/logs"), rx).is_err()) {
                    FAILED.store(true, Ordering::Release);
                    notify();
                }
            })
        else {
            FAILED.store(true, Ordering::Release);
            return None;
        };
        if tracing::subscriber::set_global_default(SubscriberLog(queue.clone())).is_err() {
            FAILED.store(true, Ordering::Release);
            drop(queue);
            let _ = writer.join();
            return None;
        }
        Some(Self { queue, writer })
    }

    pub fn finish(self) -> io::Result<()> {
        let _ = self.queue.send(None);
        self.writer
            .join()
            .map_err(|_| io::Error::other("log writer panicked"))
    }
}

fn write_log(dir: &Path, rx: mpsc::Receiver<Option<String>>) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let path = dir.join("island.log");
    let mut file = File::options().create(true).append(true).open(&path)?;
    let mut len = file.metadata()?.len();
    while let Ok(Some(line)) = rx.recv() {
        let bytes = line.len() as u64;
        if len + bytes > FILE_LIMIT {
            // 先关闭再替换上轮文件。轮转失败就停止写盘，绝不截断正在使用的文件。
            drop(file);
            fs::rename(&path, dir.join("island.log.1"))?;
            file = File::create_new(&path)?;
            len = 0;
        }
        file.write_all(line.as_bytes())?;
        len += bytes;
    }
    file.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_between_records_and_retains_only_one_backup() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("Island log {}", std::process::id()));
        fs::create_dir(&dir)?;
        File::create(dir.join("island.log"))?.set_len(FILE_LIMIT)?;
        let (tx, rx) = mpsc::channel();
        tx.send(Some("前".repeat(4096))).unwrap();
        for _ in 0..255 {
            tx.send(Some("x".repeat(16384))).unwrap();
        }
        tx.send(Some("末".repeat(2048))).unwrap();
        drop(tx);
        write_log(&dir, rx)?;
        assert_eq!(fs::read_dir(&dir)?.count(), 2);
        assert!(fs::read_to_string(dir.join("island.log.1"))?.starts_with('前'));
        assert_eq!(
            fs::read_to_string(dir.join("island.log"))?,
            "末".repeat(2048)
        );
        fs::remove_dir_all(dir)
    }
}
