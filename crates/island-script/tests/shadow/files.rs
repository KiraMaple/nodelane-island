use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

pub struct Files(pub PathBuf);

impl Files {
    pub fn new() -> Self {
        Self::in_temp("Island 影子 🐚 & %TEMP%;")
    }

    pub fn in_temp(prefix: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let serial = NEXT.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("{prefix} {}-{serial}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("creating shadow fixture directory: {e}"),
            }
        }
    }

    pub fn entry(&self, relative: &Path, id: &str, body: &str) -> PathBuf {
        self.entry_with_header(relative, id, "", body)
    }

    pub fn entry_with_header(
        &self,
        relative: &Path,
        id: &str,
        sections: &str,
        body: &str,
    ) -> PathBuf {
        let path = self.0.join("plugins").join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, format!("--[[\n==IslandPlugin==\n@id {id}\n@name Test\n@version 1\n@api 1\n==/IslandPlugin==\n{sections}]]\n{body}")).unwrap();
        path
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        if let Err(e) = crate::fs_retry::transient(|| fs::remove_dir_all(&self.0)) {
            // Keep the original assertion if it failed with a VM still running.
            assert!(
                std::thread::panicking(),
                "removing {}: {e}",
                self.0.display()
            );
        }
    }
}
