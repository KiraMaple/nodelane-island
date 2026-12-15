use super::{ENTRY, Error, Files, MAX_ENTRIES, MAX_EXPANDED, MAX_SCRIPT};
use std::{
    collections::{BTreeMap, btree_map::Entry},
    fs::{self, File},
    io::{self, Read, Write},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf, absolute},
};
use windows::Win32::{
    Foundation::HANDLE,
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
        GetFileInformationByHandle,
    },
};

fn invalid_component(s: &str) -> bool {
    if s.is_empty()
        || s.ends_with([' ', '.'])
        || s.contains(['\\', ':', '<', '>', '"', '|', '?', '*'])
        || s.chars().any(char::is_control)
        || s.encode_utf16().count() > 255
    {
        return true;
    }
    // Win32 对带扩展名的设备名、上标数字和短文件名也会做特殊解析。
    let stem = s
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "CONIN$" | "CONOUT$" | "NUL" | "AUX" | "PRN" | "CLOCK$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(n, "¹" | "²" | "³") || (n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
        })
        || stem
            .rsplit_once('~')
            .is_some_and(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

pub(super) fn validate_path(name: &str) -> Result<(), Error> {
    // 在 Path 归一化前逐段检查，拒绝空段、点段、盘符、UNC 和 NTFS 数据流。
    if name.len() > 1024 || name.split('/').count() > 32 || name.split('/').any(invalid_component) {
        return Err(Error::Path(name.into()));
    }
    Ok(())
}

pub(super) fn check_aliases(files: &Files) -> Result<(), Error> {
    // 连隐式父目录一并判重：A/x 与 a/y、a 与 a/b 在 Windows 上都存在歧义。
    let mut seen = BTreeMap::new();
    for name in files.keys() {
        let path = name.strip_suffix('/').unwrap_or(name);
        for end in path.match_indices('/').map(|(i, _)| i).chain([path.len()]) {
            let prefix = &path[..end];
            let value = (prefix, end < name.len());
            if seen
                .insert(prefix.to_uppercase(), value)
                .is_some_and(|old| old != value)
            {
                return Err(Error::Path(name.clone()));
            }
            if seen.len() > MAX_ENTRIES {
                return Err(Error::Invalid("插件包文件与目录过多"));
            }
        }
    }
    Ok(())
}

fn reparse(meta: &fs::Metadata) -> bool {
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
}

pub(super) fn directory(path: &Path) -> Result<File, Error> {
    lock_directory(path, false)
}

/// 不跟随重解析点，禁止改名和替换；仅向目录内原子发布文件时允许共享写入。
pub fn lock_directory(path: &Path, publishing: bool) -> Result<File, Error> {
    let share = if publishing {
        FILE_SHARE_READ | FILE_SHARE_WRITE
    } else {
        FILE_SHARE_READ
    };
    let file = File::options()
        .read(true)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .share_mode(share.0)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_dir() || reparse(&meta) {
        return Err(Error::Invalid("目录无效或包含重解析点"));
    }
    Ok(file)
}

/// 打包和应用更新共用只读锁；按句柄验证，路径上的链接不能冒充普通文件。
pub fn lock_file(path: &Path) -> Result<Option<(File, u64)>, Error> {
    let file = File::options()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .share_mode(FILE_SHARE_READ.0)
        .open(path)?;
    let meta = file.metadata()?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: 查询已打开文件的硬链接数，句柄和输出结构在调用期间有效。
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
        .map_err(io::Error::from)?;
    if reparse(&meta) || !meta.is_file() || info.nNumberOfLinks != 1 {
        return Ok(None);
    }
    Ok(Some((file, meta.len())))
}

pub(crate) fn read_file(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, Error> {
    let Some((file, size)) = lock_file(path)? else {
        return Ok(None);
    };
    if size > limit {
        return Err(Error::Invalid("插件文件超过大小限制"));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != size {
        return Err(Error::Invalid("打包期间插件文件大小变化"));
    }
    Ok(Some(bytes))
}

fn excluded(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    // 排除版本库、隐藏配置、常见私钥与已有发行包，避免把签名材料或旧包再次发布。
    lower.starts_with('.')
        || matches!(
            lower.as_str(),
            "id_rsa" | "id_dsa" | "id_ed25519" | "id_ecdsa" | "secrets.json"
        )
        || lower.rsplit_once('.').is_some_and(|(_, ext)| {
            matches!(
                ext,
                "pem"
                    | "key"
                    | "p12"
                    | "pfx"
                    | "p8"
                    | "pkcs8"
                    | "seed"
                    | "snk"
                    | "jks"
                    | "island"
                    | "nupkg"
            )
        })
}

fn walk(dir: &Path, prefix: &str, files: &mut Files, budget: &mut u64) -> Result<(), Error> {
    let _guard = directory(dir)?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let component = entry
            .file_name()
            .into_string()
            .map_err(|_| Error::Invalid("插件文件名不是有效 Unicode"))?;
        if excluded(&component) {
            continue;
        }
        let meta = entry.metadata()?;
        if reparse(&meta) {
            continue;
        }
        if files.len() >= MAX_ENTRIES {
            return Err(Error::Invalid("插件包条目过多"));
        }
        let name = format!("{prefix}{component}");
        validate_path(&name)?;
        if meta.is_dir() {
            let prefix = format!("{name}/");
            files.insert(prefix.clone(), Vec::new());
            walk(&entry.path(), &prefix, files, budget)?;
        } else {
            let max = if name == ENTRY {
                MAX_SCRIPT.min(*budget)
            } else {
                *budget
            };
            if let Some(bytes) = read_file(&entry.path(), max)? {
                *budget -= bytes.len() as u64;
                files.insert(name, bytes);
            }
        }
    }
    Ok(())
}

pub(super) fn collect(input: &Path) -> Result<(Files, PathBuf), Error> {
    let input = absolute(input)?;
    let mut files = Files::new();
    let meta = fs::symlink_metadata(&input)?;
    if reparse(&meta) {
        return Err(Error::Invalid("插件入口不能是重解析点"));
    }
    let sidecar = if meta.is_dir() {
        let mut budget = MAX_EXPANDED;
        walk(&input, "", &mut files, &mut budget)?;
        input.with_added_extension("store")
    } else if meta.is_file()
        && input
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lua"))
    {
        let bytes = read_file(&input, MAX_SCRIPT)?.ok_or(Error::Invalid("插件入口不能是链接"))?;
        files.insert(ENTRY.into(), bytes);
        input.with_extension("store")
    } else {
        return Err(Error::Invalid("请选择 .lua 文件或包含 init.lua 的插件目录"));
    };
    check_aliases(&files)?;
    Ok((files, sidecar))
}

pub(super) fn install(files: Files, dest: &Path) -> Result<(), Error> {
    let dest = absolute(dest)?;
    for parent in dest.ancestors().skip(1) {
        if reparse(&fs::symlink_metadata(parent)?) {
            return Err(Error::Invalid("安装目录路径包含重解析点"));
        }
    }
    let _root = directory(&dest)?;
    if fs::read_dir(&dest)?.next().transpose()?.is_some() {
        return Err(Error::Invalid("安装目录必须为空"));
    }
    // 仅复用本次创建并持有句柄的目录，碰到非预期现存文件或目录一律失败。
    let mut dirs = BTreeMap::new();
    for (name, data) in files {
        let mut path = dest.clone();
        let mut components = name.split('/');
        let leaf = components
            .next_back()
            .expect("split always yields at least one component");
        for part in components {
            path.push(part);
            if let Entry::Vacant(slot) = dirs.entry(path.clone()) {
                fs::create_dir(&path)?;
                slot.insert(directory(&path)?);
            }
        }
        if !leaf.is_empty() {
            path.push(leaf);
            File::create_new(path)?.write_all(&data)?;
        }
    }
    Ok(())
}
