//! Last self-reported Activity Priority by plugin. Absence means the plugin has not reported.

use crate::config_writer::{read_file, update_file};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Mutex,
};

pub fn priorities_path() -> Result<PathBuf> {
    Ok(
        PathBuf::from(std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA missing")?)
            .join("Island/state/priorities.toml"),
    )
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    priorities: BTreeMap<String, u8>,
}

impl State {
    fn parse(bytes: &[u8]) -> Result<Self> {
        let state: Self = toml::from_str(str::from_utf8(bytes)?)?;
        state.validate()?;
        Ok(state)
    }

    fn validate(&self) -> Result<()> {
        for (plugin, &priority) in &self.priorities {
            check_priority(plugin, priority)?;
        }
        Ok(())
    }
}

fn check_priority(plugin: &str, priority: u8) -> Result<()> {
    ensure!(
        priority <= 100,
        "Priority {priority} for {plugin:?} is outside 0..=100"
    );
    Ok(())
}

pub fn load_priorities(path: &Path) -> Result<BTreeMap<String, u8>> {
    Ok(State::parse(&read_file(path)?.unwrap_or_default())?.priorities)
}

fn update_cache(path: &Path, update: impl FnMut(&[u8]) -> Result<Option<String>>) -> Result<bool> {
    static CACHE_WRITERS: Mutex<()> = Mutex::new(());
    let _guard = CACHE_WRITERS.lock().unwrap_or_else(|e| e.into_inner());
    update_file(path, update)
}

pub(crate) fn save_snapshot(path: &Path, priorities: BTreeMap<String, u8>) -> Result<()> {
    let state = State { priorities };
    state.validate()?;
    update_cache(path, |_| Ok(Some(toml::to_string(&state)?)))?;
    Ok(())
}

/// Merge only the supplied observations, in order. An actual report of 50 is distinct from
/// a missing entry. Returns true only when at least one persisted Priority changed.
pub fn save_priorities<'a>(
    path: &Path,
    observations: impl IntoIterator<Item = (&'a str, u8)>,
) -> Result<bool> {
    let mut latest = BTreeMap::new();
    for (plugin, priority) in observations {
        check_priority(plugin, priority)?;
        latest.insert(plugin, priority);
    }
    if latest.is_empty() {
        return Ok(false);
    }
    update_cache(path, |source| {
        // A real observation can rebuild this machine-owned cache. Filesystem errors are
        // handled by update_file before this closure and never trigger recovery.
        let mut state = State::parse(source).unwrap_or_default();
        if latest
            .iter()
            .all(|(id, p)| state.priorities.get(*id) == Some(p))
        {
            return Ok(None);
        }
        state
            .priorities
            .extend(latest.iter().map(|(&id, &p)| (id.to_owned(), p)));
        Ok(Some(toml::to_string(&state)?))
    })
}
