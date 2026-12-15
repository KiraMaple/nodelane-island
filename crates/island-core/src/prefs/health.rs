use std::{path::PathBuf, sync::Arc};

/// Health of a discovered plugin or an entry whose Header could not be loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginHealth {
    Running,
    Disabled,
    Warning {
        recent_errors: usize,
        watchdog_hits: u64,
        abandoned_generations: u64,
    },
    SafeMode {
        reason: Arc<str>,
        module_path: Option<PathBuf>,
    },
    Fatal {
        error: Arc<str>,
    },
    Unloaded {
        path: PathBuf,
        reason: Arc<str>,
    },
}

impl PluginHealth {
    pub fn running(&self) -> bool {
        matches!(self, Self::Running | Self::Warning { .. })
    }
}
