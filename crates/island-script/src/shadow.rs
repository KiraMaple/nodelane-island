//! Immutable Native Module files for one plugin generation.
#[cfg(test)]
#[path = "../tests/shadow/prepare.rs"]
mod tests;

use crate::{PluginSpec, fs_retry};
use std::{
    fs::{self, File},
    io::{self, Read},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
    time::Instant,
};
use windows::{
    Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::FILE_SHARE_READ,
        System::Memory::{CreateFileMappingW, PAGE_READONLY, SEC_IMAGE_NO_EXECUTE},
    },
    core::Owned,
};

/// Publish `root/<plugin>/<generation>` only after the entry and the entire DLL set agree.
/// The lifecycle owner removes the returned directory once its plugin thread has exited.
pub(crate) fn prepare(
    root: &Path,
    spec: &PluginSpec,
    generation: u64,
    directory_plugin: bool,
) -> io::Result<PathBuf> {
    let parent = std::path::absolute(root)?.join(&spec.id);
    fs::create_dir_all(&parent)?;
    let directory = parent.join(generation.to_string());
    let staging = parent.join(format!(".{generation}.copying"));
    // Copy attempts and rollback after a partial copy share one linker's grace period.
    let deadline = Instant::now() + fs_retry::WINDOW;
    fs_retry::until(deadline, || {
        fs::create_dir(&staging)?;
        let copy = (|| {
            if directory.try_exists()? {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "shadow generation already exists",
                ));
            }
            copy_generation(spec, directory_plugin, &staging)?;
            fs::rename(&staging, &directory)
        })();
        if copy.is_err() {
            fs_retry::until(deadline, || fs::remove_dir_all(&staging))?;
        }
        copy
    })?;
    Ok(directory)
}

fn locked_reader(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(path)
}

fn copy_generation(spec: &PluginSpec, recursive: bool, staging: &Path) -> io::Result<()> {
    let source = spec
        .source
        .parent()
        .ok_or_else(|| io::Error::other("missing plugin directory"))?;
    let mut entry = locked_reader(&spec.source)?;
    let mut script = Vec::new();
    entry.read_to_end(&mut script)?;
    if script != spec.script.as_bytes() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "plugin entry changed since discovery",
        ));
    }

    let paths = plugin_dlls(source, recursive)?;
    // Deny writes and replacements to *all* inputs together until the last copy finishes.
    let mut files = Vec::with_capacity(paths.len());
    for path in &paths {
        let file = locked_reader(&source.join(path)).map_err(retry_removed_dll)?;
        // SAFETY: The borrowed file is live. Windows checks its image structure without
        // executing DllMain or resolving imports. Only the new mapping handle is owned.
        let _image = unsafe {
            Owned::new(
                CreateFileMappingW(
                    HANDLE(file.as_raw_handle()),
                    None,
                    PAGE_READONLY | SEC_IMAGE_NO_EXECUTE,
                    0,
                    0,
                    None,
                )
                .map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::WouldBlock,
                        format!("incomplete DLL image {}: {e}", path.display()),
                    )
                })?,
            )
        };
        files.push(file);
    }
    for (path, file) in paths.iter().zip(&mut files) {
        let dest = staging.join(path);
        fs::create_dir_all(dest.parent().expect("DLL is below staging"))?;
        if io::copy(file, &mut File::create_new(dest)?)? != file.metadata()?.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "incomplete DLL copy",
            ));
        }
    }
    if paths != plugin_dlls(source, recursive)? {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "plugin DLL set changed during copy",
        ));
    }
    Ok(())
}

fn plugin_dlls(dir: &Path, directory_plugin: bool) -> io::Result<Vec<PathBuf>> {
    let mut paths = dll_paths(dir, directory_plugin).map_err(retry_removed_dll)?;
    if !directory_plugin {
        paths.retain(|name| !name.as_os_str().as_encoded_bytes().starts_with(b"."));
    }
    Ok(paths)
}

fn retry_removed_dll(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::NotFound {
        io::Error::new(io::ErrorKind::WouldBlock, error)
    } else {
        error
    }
}

pub(crate) fn dll_paths(dir: &Path, recursive: bool) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let mut dirs = vec![PathBuf::new()];
    while let Some(relative) = dirs.pop() {
        for entry in fs::read_dir(dir.join(&relative))? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = relative.join(entry.file_name());
            if recursive && kind.is_dir() {
                dirs.push(path);
            } else if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("dll"))
                && (kind.is_file() || kind.is_symlink() && fs::metadata(entry.path())?.is_file())
            {
                paths.push(path);
            }
        }
    }
    paths.sort_unstable();
    Ok(paths)
}
