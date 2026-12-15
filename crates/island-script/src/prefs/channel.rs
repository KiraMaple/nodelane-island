//! Per-selection output and one-shot preview replies. Neither channel owns a Lua value.
use crate::{
    GenerationState, HostError,
    mailbox::{INBOX_FULL, event, signal},
};
use island_core::prefs::{
    ActionId, ActionPayload, PREVIEW_TIMEOUT, PrefsActionEvent, PrefsUpdate, PreviewOutcome,
    PreviewRequest, PreviewUnavailable,
};
use std::{
    os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};
use windows::Win32::{
    Foundation::{HANDLE, WAIT_OBJECT_0},
    System::Threading::{
        CreateWaitableTimerW, INFINITE, ResetEvent, SetWaitableTimer, WaitForSingleObject,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrefsSessionId(u64);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrefsCapabilities {
    pub preferences: bool,
    pub preview: bool,
}

#[derive(Default)]
struct PageState {
    latest: Option<PrefsUpdate>,
    error: Option<PrefsUpdate>,
    pending_actions: usize,
    wake_on_idle: bool,
    closed: bool,
}

pub(crate) struct PageSlot {
    pub id: PrefsSessionId,
    generation: Weak<GenerationState>,
    ready: OwnedHandle,
    state: Mutex<PageState>,
}

impl PageSlot {
    fn new(generation: &Arc<GenerationState>) -> windows::core::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("exhausted all preference session ids");
        Ok(Self {
            id: PrefsSessionId(id),
            generation: Arc::downgrade(generation),
            ready: event(true)?,
            state: Mutex::default(),
        })
    }

    pub fn is_open(&self) -> bool {
        self.open_generation().is_some()
    }

    pub(super) fn open_generation(&self) -> Option<Arc<GenerationState>> {
        if self.state.lock().expect("preference session lock").closed {
            return None;
        }
        self.generation.upgrade().filter(|g| g.is_active())
    }

    pub fn begin_action(&self) -> bool {
        let mut state = self.state.lock().expect("preference session lock");
        if state.closed || matches!(state.error, Some(PrefsUpdate::InputFailed(_))) {
            return false;
        }
        state.pending_actions += 1;
        true
    }

    pub fn finish_actions(&self, count: usize) {
        let mut state = self.state.lock().expect("preference session lock");
        if state.closed {
            return;
        }
        state.pending_actions -= count;
        // 仅主动订阅的窗口需要无重绘回执，其他调用方仍可假定唤醒必有页面更新。
        if state.pending_actions == 0 && std::mem::take(&mut state.wake_on_idle) {
            signal(&self.ready);
        }
    }

    pub fn publish(&self, update: PrefsUpdate) {
        let mut state = self.state.lock().expect("preference session lock");
        if state.closed {
            return;
        }
        // 输入失败是动作边界，窗口读取前不能被异步重建或普通错误冲掉。
        let rejected = matches!(state.error, Some(PrefsUpdate::InputFailed(_)));
        let previous = match update {
            PrefsUpdate::Failed(_) | PrefsUpdate::InputFailed(_) => {
                if !rejected {
                    state.error = Some(update);
                }
                None
            }
            update => {
                state.closed = matches!(update, PrefsUpdate::Closed);
                if state.closed {
                    // 换代可能放弃仍在执行的回调，关闭本身就是最终回执。
                    state.pending_actions = 0;
                    state.wake_on_idle = false;
                }
                if state.closed || !rejected {
                    state.error = None;
                }
                state.latest.replace(update)
            }
        };
        signal(&self.ready);
        drop(state);
        drop(previous);
    }

    fn close(&self) {
        if let Some(generation) = self.generation.upgrade() {
            generation.inbox.close_prefs(self.id);
        }
    }
}

/// One plugin selection across the preference window, including switches to offline plugins.
#[derive(Clone, Default)]
pub(crate) struct Selection(Arc<Mutex<Weak<PageSlot>>>);

impl Selection {
    pub fn open(
        &self,
        generation: Option<Arc<GenerationState>>,
    ) -> Result<Option<PrefsSession>, HostError> {
        let mut selected = self.0.lock().expect("selected plugin lock");
        if let Some(old) = std::mem::take(&mut *selected).upgrade() {
            old.close();
        }
        let Some(generation) = generation.filter(|g| g.is_active()) else {
            return Ok(None);
        };
        let slot = Arc::new(PageSlot::new(&generation)?);
        if generation.inbox.open_prefs(slot.clone()) {
            *selected = Arc::downgrade(&slot);
            Ok(Some(PrefsSession {
                selection: self.clone(),
                slot,
            }))
        } else {
            Ok(None)
        }
    }
}

/// Sole window-side owner. Dropping the selection revokes it before enqueuing Lua cleanup.
pub struct PrefsSession {
    selection: Selection,
    slot: Arc<PageSlot>,
}

impl PrefsSession {
    pub fn id(&self) -> PrefsSessionId {
        self.slot.id
    }

    pub fn wake_handle(&self) -> BorrowedHandle<'_> {
        self.slot.ready.as_handle()
    }

    /// Drain while the handle is signaled. An unread valid page precedes its latest error.
    /// A newer page supersedes ordinary errors. Closing the selection discards both.
    pub fn try_take(&self) -> Option<PrefsUpdate> {
        let mut state = self.slot.state.lock().expect("preference session lock");
        let update = state.latest.take().or_else(|| state.error.take());
        // 最后一个动作可能没有发布页面，空回执也要在同一把锁下复位。
        if state.error.is_none() {
            // SAFETY: All producers signal under the same lock. This session owns the event.
            unsafe { ResetEvent(HANDLE(self.slot.ready.as_raw_handle())) }
                .expect("owned preference event");
        }
        update
    }

    /// 排空 `try_take` 后调用。若动作仍在排队或执行，订阅最后一个动作结束时的唤醒，
    /// 即使没有新页面也会唤醒一次。收到唤醒后再次排空并检查。
    /// 排空后并发到达的页面或错误也须先读完，才能离开当前会话。
    pub fn pending_actions(&self) -> bool {
        let mut state = self.slot.state.lock().expect("preference session lock");
        state.wake_on_idle = state.pending_actions != 0;
        state.wake_on_idle || state.latest.is_some() || state.error.is_some()
    }

    pub fn action(&self, id: ActionId, payload: ActionPayload) -> bool {
        self.slot.generation.upgrade().is_some_and(|generation| {
            generation
                .inbox
                .prefs_action(self.id(), PrefsActionEvent { id, payload })
        })
    }
}

impl Drop for PrefsSession {
    fn drop(&mut self) {
        let mut selected = self.selection.0.lock().expect("selected plugin lock");
        if selected.ptr_eq(&Arc::downgrade(&self.slot)) {
            *selected = Weak::new();
            self.slot.close();
        }
    }
}

pub(crate) struct PreviewSlot {
    generation: Option<Weak<GenerationState>>,
    deadline: Instant,
    timer: OwnedHandle,
    outcome: Mutex<Option<PreviewOutcome>>,
}

impl PreviewSlot {
    fn expired(&self) -> bool {
        // Windows 计时器可能略早于 Instant 到点；调用方已判超时的排队预览不能再进入 Lua。
        // SAFETY: 零等待只检查本槽持有的手动复位计时器，不消耗信号。
        Instant::now() >= self.deadline
            || unsafe {
                WaitForSingleObject(HANDLE(self.timer.as_raw_handle()), 0) == WAIT_OBJECT_0
            }
    }

    fn running(&self) -> bool {
        self.generation
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|g| g.is_active())
    }

    fn arm(&self, at: Instant) -> windows::core::Result<()> {
        // Zero is an absolute FILETIME in the past. A negative interval, even one tick,
        // can defer an already completed reply until the next system timer tick.
        let ticks = at
            .saturating_duration_since(Instant::now())
            .as_nanos()
            .div_ceil(100);
        let due = -(ticks as i64); // at most PREVIEW_TIMEOUT
        // SAFETY: The slot owns this one-shot timer. No APC or borrowed data survives the call.
        unsafe {
            SetWaitableTimer(
                HANDLE(self.timer.as_raw_handle()),
                &due,
                0,
                None,
                None,
                false,
            )
        }
    }

    pub(crate) fn complete(&self, result: PreviewOutcome) {
        let mut outcome = self.outcome.lock().expect("preview reply lock");
        if outcome.is_none() && !self.expired() {
            *outcome = Some(if self.running() {
                result
            } else {
                Err(PreviewUnavailable::NotRunning)
            });
            self.arm(Instant::now()).expect("owned preview timer");
        }
    }
}

/// Bound to one generation and one request. The Win32 wait handle signals on reply or at
/// the original 300 ms deadline, including time spent waiting in the plugin inbox.
pub struct PendingPreview {
    slot: Arc<PreviewSlot>,
    taken: bool,
}

impl PendingPreview {
    pub(crate) fn request(
        generation: Option<Arc<GenerationState>>,
        request: PreviewRequest,
    ) -> Result<Self, HostError> {
        let deadline = Instant::now() + PREVIEW_TIMEOUT;
        // SAFETY: The unnamed manual-reset timer is transferred to OwnedHandle exactly once.
        let timer =
            unsafe { OwnedHandle::from_raw_handle(CreateWaitableTimerW(None, true, None)?.0) };
        let target = match generation.as_ref().filter(|g| g.is_active()) {
            None => Err(PreviewUnavailable::NotRunning),
            Some(g) if g.inbox.lacks_preview() => Err(PreviewUnavailable::NotImplemented),
            Some(g) => Ok(g),
        };
        let slot = Arc::new(PreviewSlot {
            generation: generation.as_ref().map(Arc::downgrade),
            deadline,
            timer,
            outcome: Mutex::new(target.as_ref().err().cloned().map(Err)),
        });
        if let Ok(generation) = target {
            // Arm before enqueue: the VM may complete the request inside push.
            slot.arm(deadline)?;
            if !generation
                .inbox
                .push(crate::PluginEvent::Preview(PreviewJob {
                    request,
                    reply: Arc::downgrade(&slot),
                }))
            {
                let unavailable = if generation.is_active() {
                    PreviewUnavailable::Failed(INBOX_FULL.into())
                } else {
                    PreviewUnavailable::NotRunning
                };
                slot.complete(Err(unavailable));
            }
        } else {
            slot.arm(Instant::now())?;
        }
        Ok(Self { slot, taken: false })
    }

    pub fn wake_handle(&self) -> BorrowedHandle<'_> {
        self.slot.timer.as_handle()
    }

    pub fn try_take(&mut self) -> Option<PreviewOutcome> {
        if self.taken {
            return None;
        }
        let mut outcome = self.slot.outcome.lock().expect("preview reply lock");
        let result = if !self.slot.running() {
            outcome.take();
            Err(PreviewUnavailable::NotRunning)
        } else if let Some(result) = outcome.take() {
            result
        } else if self.slot.expired() {
            Err(PreviewUnavailable::TimedOut)
        } else {
            return None;
        };
        self.taken = true;
        Some(result)
    }

    /// Blocking convenience for background clients that have not consumed the reply.
    pub fn wait(mut self) -> PreviewOutcome {
        if self.taken {
            return Err(PreviewUnavailable::Failed(
                "preview reply already consumed".into(),
            ));
        }
        if let Some(result) = self.try_take() {
            return result;
        }
        // SAFETY: The request owns its armed timer throughout this wait.
        let result =
            unsafe { WaitForSingleObject(HANDLE(self.slot.timer.as_raw_handle()), INFINITE) };
        assert_eq!(result, WAIT_OBJECT_0, "owned preview timer");
        self.try_take().unwrap_or(Err(PreviewUnavailable::TimedOut))
    }
}

/// Opaque request envelope in the bounded PluginEvent inbox.
#[derive(Clone, Debug)]
pub struct PreviewJob {
    pub(crate) request: PreviewRequest,
    pub(crate) reply: Weak<PreviewSlot>,
}

impl PreviewJob {
    pub(crate) fn try_start(&self) -> bool {
        let Some(slot) = self.reply.upgrade() else {
            return false;
        };
        if slot.running() {
            return !slot.expired();
        }
        // Retirement can revoke the generation just after pop and before the inbox drains.
        slot.complete(Err(PreviewUnavailable::NotRunning));
        false
    }

    pub(crate) fn complete(&self, result: PreviewOutcome) {
        if let Some(slot) = self.reply.upgrade() {
            slot.complete(result);
        }
    }
}
