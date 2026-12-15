use anyhow::Result;
use island_win::named_objects::{Event, create_named_mutex};
use std::{
    os::windows::io::OwnedHandle,
    path::PathBuf,
    sync::Arc,
    thread::{self, JoinHandle},
};

const PREFIX: &str = r"Local\Island.SingleInstance";

pub(crate) struct Primary {
    // Release our event handle before the mutex name becomes available again.
    activate: Arc<Event>,
    ready: Event,
    pub(crate) import: Option<PathBuf>,
    _mutex: OwnedHandle,
}

/// A secondary launch requests activation and returns None.
pub(crate) fn acquire(import: Option<PathBuf>) -> Result<Option<Primary>> {
    acquire_with_prefix(PREFIX, import)
}

fn acquire_with_prefix(prefix: &str, import: Option<PathBuf>) -> Result<Option<Primary>> {
    // Every contender holds the same event before publishing or observing the
    // mutex. Even a secondary that exits before listen() can leave a pending wake.
    let activate = Event::auto_reset(Some(&format!("{prefix}.Activate")))?;
    // 手动复位让所有并发启动的导入请求都能等到同一托盘。
    let ready = Event::create(Some(&format!("{prefix}.Ready")), true)?;
    let Some(mutex) = create_named_mutex(&format!("{prefix}.Mutex"))? else {
        // 在通知前交出本次启动的前台权限；隔离测试只操作自己的命名对象。
        if prefix == PREFIX {
            let result = island_win::preferences::allow_activation(&ready, import.as_deref());
            if import.is_some() {
                result.inspect_err(|error| {
                    island_win::preferences::import_error(&format!(
                        "未能将插件包交给正在运行的 NodeLane Island。请退出其他副本后重试。\n\n{error}"
                    ));
                })?;
                return Ok(None);
            }
        }
        activate.signal()?;
        return Ok(None);
    };
    Ok(Some(Primary {
        activate: Arc::new(activate),
        ready,
        import,
        _mutex: mutex,
    }))
}

impl Primary {
    /// Overlapping requests to bring the preferences window forward may coalesce.
    pub(crate) fn listen(
        &mut self,
        mut callback: impl FnMut() + Send + 'static,
    ) -> Result<Listener<'_>> {
        self.ready.signal()?;
        let stop = Arc::new(Event::auto_reset(None)?);
        let cancel = stop.clone();
        let activate = self.activate.clone();
        let worker = thread::Builder::new()
            .name("Island activation".into())
            .spawn(move || {
                loop {
                    match activate.wait_or_cancel(&cancel) {
                        Ok(true) => callback(),
                        Ok(false) => break,
                        Err(error) => {
                            tracing::error!(%error, "waiting for Island activation");
                            break;
                        }
                    }
                }
            })?;
        Ok(Listener {
            _primary: self,
            stop,
            worker: Some(worker),
        })
    }
}

#[must_use = "keep the listener alive while accepting activation requests"]
pub(crate) struct Listener<'a> {
    _primary: &'a mut Primary,
    stop: Arc<Event>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for Listener<'_> {
    fn drop(&mut self) {
        self.stop.signal().expect("listener owns its stop event");
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            tracing::error!("Island activation callback panicked");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        env, process,
        sync::{Barrier, mpsc},
        time::Duration,
    };

    const TIMEOUT: Duration = Duration::from_secs(5);

    #[test]
    fn contenders_elect_one_primary_and_wake_it_before_and_after_listen() -> Result<()> {
        const CONTENDERS: usize = 8;
        let prefix = format!(r"Local\Island.Test.Race.{}", process::id());
        let start = Barrier::new(CONTENDERS);
        let winners = thread::scope(|scope| {
            let attempts: Vec<_> = (0..CONTENDERS)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        acquire_with_prefix(&prefix, None)
                    })
                })
                .collect();
            attempts
                .into_iter()
                .map(|attempt| attempt.join().unwrap())
                .collect::<Result<Vec<_>>>()
        })?;
        let mut winners = winners.into_iter().flatten();
        let mut primary = winners.next().expect("one contender creates the mutex");
        assert!(winners.next().is_none());

        let (tx, rx) = mpsc::channel();
        let listener = primary.listen(move || tx.send(()).unwrap())?;
        rx.recv_timeout(TIMEOUT)?;
        assert!(acquire_with_prefix(&prefix, None)?.is_none());
        rx.recv_timeout(TIMEOUT)?;
        drop(listener);
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        drop(primary);
        assert!(acquire_with_prefix(&prefix, None)?.is_some());
        Ok(())
    }

    #[test]
    fn shutdown_joins_the_current_callback_with_another_activation_pending() -> Result<()> {
        let prefix = format!(r"Local\Island.Test.Shutdown.{}", process::id());
        let mut primary = acquire_with_prefix(&prefix, None)?.unwrap();
        let (called, calls) = mpsc::channel();
        let (release, gate) = mpsc::channel::<()>();
        let listener = primary.listen(move || {
            called.send(()).unwrap();
            let _ = gate.recv_timeout(TIMEOUT);
        })?;
        assert!(acquire_with_prefix(&prefix, None)?.is_none());
        calls.recv_timeout(TIMEOUT)?;

        // Queue both wakes while the first callback is still running.
        assert!(acquire_with_prefix(&prefix, None)?.is_none());
        listener.stop.signal()?;
        drop(release);
        drop(listener);
        assert_eq!(calls.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        Ok(())
    }

    #[test]
    fn secondary_process_activates_a_listening_primary() -> Result<()> {
        const PARENT_PID: &str = "ISLAND_TEST_ACTIVATION_PARENT_PID";
        let prefix = |pid: u32| format!(r"Local\Island.Test.Process.{pid}");
        if let Some(pid) = env::var_os(PARENT_PID) {
            let pid = pid.to_str().unwrap().parse()?;
            assert!(acquire_with_prefix(&prefix(pid), None)?.is_none());
            return Ok(());
        }

        let mut primary = acquire_with_prefix(&prefix(process::id()), None)?.unwrap();
        let (tx, rx) = mpsc::channel();
        let listener = primary.listen(move || tx.send(()).unwrap())?;
        let child = process::Command::new(env::current_exe()?)
            .arg("--exact")
            .arg("single_instance::tests::secondary_process_activates_a_listening_primary")
            .env(PARENT_PID, process::id().to_string())
            .output()?;
        assert!(child.status.success(), "{child:?}");
        rx.recv_timeout(TIMEOUT)?;
        drop(listener);
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        Ok(())
    }
}
