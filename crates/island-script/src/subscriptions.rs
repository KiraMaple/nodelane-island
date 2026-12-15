//! Plugin-thread registrations. Callbacks are cloned out before entering Lua so that
//! any callback can cancel itself, cancel a sibling, or register another subscription.
use crate::{GenerationState, mailbox::wait_ms, native::handle_value};
use mlua::{Function, Lua, Table, Value};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    rc::Rc,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{DUPLICATE_HANDLE_OPTIONS, DuplicateHandle, HANDLE},
    System::{
        SystemServices::MAXIMUM_WAIT_OBJECTS,
        Threading::{GetCurrentProcess, INFINITE, SYNCHRONIZATION_SYNCHRONIZE},
    },
};

enum Source {
    Event(String),
    Notifications,
    Timer {
        at: Instant,
        period: Option<Duration>,
    },
    Wait(OwnedHandle),
}

pub(crate) struct Subscriptions {
    state: Arc<GenerationState>,
    next: Cell<u64>,
    entries: RefCell<BTreeMap<u64, (Source, Function)>>,
}

impl Subscriptions {
    pub fn install(
        lua: &Lua,
        island: &Table,
        state: Arc<GenerationState>,
        key: String,
    ) -> mlua::Result<Rc<Self>> {
        let subscriptions = Rc::new(Self {
            state,
            next: Cell::default(),
            entries: RefCell::default(),
        });
        for (name, repeat) in [("after", false), ("every", true)] {
            let subs = subscriptions.clone();
            island.set(
                name,
                lua.create_function(move |lua, (ms, f): (f64, Function)| {
                    let interval = Duration::try_from_secs_f64(ms / 1000.0).map_err(|_| {
                        mlua::Error::runtime("expected a nonnegative timer interval in ms")
                    })?;
                    if repeat && interval.is_zero() {
                        return Err(mlua::Error::runtime("every requires a positive interval"));
                    }
                    let at = Instant::now()
                        .checked_add(interval)
                        .ok_or_else(|| mlua::Error::runtime("timer deadline is out of range"))?;
                    subs.add(
                        lua,
                        Source::Timer {
                            at,
                            period: repeat.then_some(interval),
                        },
                        f,
                    )
                })?,
            )?;
        }
        let subs = subscriptions.clone();
        island.set(
            "on",
            lua.create_function(move |lua, (name, f): (String, Function)| {
                subs.add(lua, Source::Event(name), f)
            })?,
        )?;
        let subs = subscriptions.clone();
        let notifications = lua.create_table()?;
        notifications.set("key", key.as_str())?;
        notifications.set(
            "watch",
            lua.create_function(move |lua, (options, f): (Table, Function)| {
                let source = match (
                    options.raw_get::<Value>("source")?,
                    options.raw_get::<Value>("fallback")?,
                ) {
                    (Value::String(name), Value::Nil | Value::Boolean(false))
                        if crate::notifications::valid_source(&name.to_str()?) =>
                    {
                        Some(name.to_str()?.to_string())
                    }
                    (Value::Nil, Value::Boolean(true)) => None,
                    _ => {
                        return Err(mlua::Error::runtime(
                            "notifications.watch 需要指定 source 或 fallback=true",
                        ));
                    }
                };
                let default_enabled = crate::ui::flag(&options, "default_enabled")?;
                if source.is_none()
                    && (default_enabled.is_some()
                        || options.contains_key("activation_keys")?
                        || options.contains_key("activation_origins")?)
                {
                    return Err(mlua::Error::runtime(
                        "default_enabled、activation_keys 和 activation_origins 仅用于具体来源",
                    ));
                }
                let list = |key: &str, valid: fn(&str) -> bool| {
                    let Some(array) = options.raw_get::<Option<Table>>(key)? else {
                        return Ok(Vec::new());
                    };
                    crate::ui::read_array(array, |v: Value| {
                        if let Value::String(s) = v {
                            let value = s.to_str()?.to_ascii_lowercase();
                            if valid(&value) {
                                return Ok(value);
                            }
                        }
                        Err(mlua::Error::runtime(format!("{key} 含无效条目")))
                    })
                };
                let activation = crate::notifications::Activation {
                    keys: list("activation_keys", crate::notifications::marker)?,
                    origins: list("activation_origins", crate::notifications::valid_origin)?,
                };
                let id = subs.next.get();
                let ticket = subs.add(lua, Source::Notifications, f)?;
                subs.state.notifications.add(
                    &subs.state,
                    id,
                    key.clone(),
                    source,
                    default_enabled.unwrap_or(false),
                    activation,
                );
                subs.state.diagnostics.changed();
                Ok(ticket)
            })?,
        )?;
        island.set("notifications", notifications)?;
        let subs = subscriptions.clone();
        island.set(
            "wait",
            lua.create_function(move |lua, (h, f): (Value, Function)| {
                let count = subs
                    .entries
                    .borrow()
                    .values()
                    .filter(|(s, _)| matches!(s, Source::Wait(_)))
                    .count();
                // Win32 reserves a slot for the message queue and the pump owns the inbox slot.
                if count >= MAXIMUM_WAIT_OBJECTS as usize - 2 {
                    return Err(mlua::Error::runtime("Win32 wait set is full"));
                }
                let h = HANDLE(handle_value(lua, h)? as *mut _);
                let mut duplicate = HANDLE::default();
                // SAFETY: DuplicateHandle validates the process-local kernel handle. The pump owns
                // the duplicate until cancellation, independent of the plugin's original handle.
                let owned = unsafe {
                    let process = GetCurrentProcess();
                    DuplicateHandle(
                        process,
                        h,
                        process,
                        &mut duplicate,
                        SYNCHRONIZATION_SYNCHRONIZE.0,
                        false,
                        DUPLICATE_HANDLE_OPTIONS::default(),
                    )
                    .map_err(mlua::Error::external)?;
                    OwnedHandle::from_raw_handle(duplicate.0)
                };
                subs.add(lua, Source::Wait(owned), f)
            })?,
        )?;
        Ok(subscriptions)
    }

    fn add(self: &Rc<Self>, lua: &Lua, source: Source, f: Function) -> mlua::Result<Table> {
        let id = self.next.get();
        self.next.set(
            id.checked_add(1)
                .ok_or_else(|| mlua::Error::runtime("subscription ids exhausted"))?,
        );
        let weak = Rc::downgrade(self);
        let settings = matches!(&source, Source::Event(name) if name == "settings");
        let ticket = lua.create_table()?;
        ticket.set(
            "cancel",
            lua.create_function(move |_, _: Table| {
                if let Some(subs) = weak.upgrade()
                    && let Some((source, _)) = subs.entries.borrow_mut().remove(&id)
                {
                    if matches!(source, Source::Notifications) {
                        subs.state.notifications.remove(subs.state.handle, Some(id));
                        subs.state.diagnostics.changed();
                    } else if settings
                        && subs
                            .state
                            .settings_listeners
                            .fetch_sub(1, Ordering::Release)
                            == 1
                    {
                        subs.state.diagnostics.changed();
                    }
                }
                Ok(())
            })?,
        )?;
        self.entries.borrow_mut().insert(id, (source, f));
        if settings
            && self
                .state
                .settings_listeners
                .fetch_add(1, Ordering::Release)
                == 0
        {
            self.state.diagnostics.changed();
        }
        Ok(ticket)
    }

    pub fn listeners(&self, name: &str) -> Vec<u64> {
        self.entries
            .borrow()
            .iter()
            .filter_map(|(&id, (s, _))| matches!(s, Source::Event(n) if n == name).then_some(id))
            .collect()
    }

    pub fn notifications(&self) -> Vec<u64> {
        self.entries
            .borrow()
            .iter()
            .filter_map(|(&id, (s, _))| matches!(s, Source::Notifications).then_some(id))
            .collect()
    }

    pub fn callback(&self, id: u64) -> Option<Function> {
        self.entries.borrow().get(&id).map(|(_, f)| f.clone())
    }

    pub fn due(&self, now: Instant) -> Vec<u64> {
        self.entries
            .borrow()
            .iter()
            .filter_map(|(&id, (s, _))| {
                matches!(s, Source::Timer { at, .. } if *at <= now).then_some(id)
            })
            .collect()
    }

    pub fn fire_timer(&self, id: u64) -> Option<Function> {
        let mut entries = self.entries.borrow_mut();
        let (Source::Timer { at, period }, f) = entries.get_mut(&id)? else {
            return None;
        };
        let callback = f.clone();
        if let Some(next) = period.and_then(|p| Instant::now().checked_add(p)) {
            *at = next;
        } else {
            entries.remove(&id);
        }
        Some(callback)
    }

    /// Only borrowed by the owning thread between callbacks. No Lua runs while the
    /// kernel is waiting. The inbox retains its own handle for the entire generation.
    pub fn wait_set(&self, inbox: HANDLE, last_wait: Option<u64>) -> (Vec<HANDLE>, Vec<u64>, u32) {
        let mut handles = Vec::new();
        let mut ids = Vec::new();
        let mut deadline: Option<Instant> = None;
        for (&id, (s, _)) in self.entries.borrow().iter() {
            match s {
                Source::Wait(h) => {
                    handles.push(HANDLE(h.as_raw_handle()));
                    ids.push(id);
                }
                Source::Timer { at, .. } => {
                    deadline = Some(deadline.map_or(*at, |old| old.min(*at)))
                }
                Source::Event(_) | Source::Notifications => (),
            }
        }
        // The kernel selects the first signaled handle. Rotate external registrations so that
        // even a permanently signaled manual-reset event cannot starve another subscription.
        if let Some(last) = last_wait {
            let start = ids.partition_point(|&id| id <= last);
            ids.rotate_left(start);
            handles.rotate_left(start);
        }
        // The pump services the inbox on every wake, including wakes for external handles.
        handles.push(inbox);
        let timeout = deadline.map_or(INFINITE, |at| {
            wait_ms(at.saturating_duration_since(Instant::now()))
        });
        (handles, ids, timeout)
    }
}
