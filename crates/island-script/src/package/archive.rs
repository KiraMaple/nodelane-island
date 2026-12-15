use super::{
    ENTRY, Error, Files, ICON, MAX_ENTRIES, MAX_EXPANDED, MAX_MANIFEST, MAX_PACKAGE, MAX_SCRIPT,
    MIB, PLUGIN_ZIP, README, files,
};
use std::io::{Cursor, Read, Write};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use zip::{
    CompressionMethod, DateTime, ZipArchive, ZipWriter, unstable::read::ZipIterable,
    write::SimpleFileOptions,
};

pub(super) fn encode(files: &Files) -> Result<Vec<u8>, Error> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    // BTreeMap 固定条目顺序，时间固定为 ZIP 纪元；内层 ZIP 原样存放，不二次压缩。
    let options = SimpleFileOptions::default().last_modified_time(DateTime::default());
    for (name, bytes) in files {
        if name.ends_with('/') {
            writer.add_directory(name, options)?;
            continue;
        }
        let compression = if name == PLUGIN_ZIP {
            CompressionMethod::Stored
        } else {
            CompressionMethod::Deflated
        };
        writer.start_file(name, options.compression_method(compression))?;
        writer.write_all(bytes)?;
    }
    let bytes = writer.finish()?.into_inner();
    if bytes.len() as u64 > MAX_PACKAGE {
        return Err(Error::Invalid("插件包超过 64 MiB"));
    }
    Ok(bytes)
}

pub(super) fn read_package(bytes: &[u8]) -> Result<Files, Error> {
    read(bytes, 16, MAX_PACKAGE + 6 * MIB, |name| {
        Ok(match name {
            PLUGIN_ZIP => MAX_PACKAGE,
            ICON | README => MIB,
            "[Content_Types].xml" | "_rels/.rels" => MAX_MANIFEST,
            name if name.ends_with(".nuspec") && !name.contains('/') => MAX_MANIFEST,
            name if name.starts_with("package/services/metadata/core-properties/")
                && name.ends_with(".psmdcp") =>
            {
                MAX_MANIFEST
            }
            _ => return Err(Error::Path(name.into())),
        })
    })
}

pub(super) fn read_plugin(bytes: &[u8]) -> Result<Files, Error> {
    read(bytes, MAX_ENTRIES, MAX_EXPANDED, |name| {
        Ok(if name == ENTRY {
            MAX_SCRIPT
        } else {
            MAX_EXPANDED
        })
    })
}

fn read(
    bytes: &[u8],
    max_entries: usize,
    mut budget: u64,
    limit: impl Fn(&str) -> Result<u64, Error>,
) -> Result<Files, Error> {
    if bytes.len() as u64 > MAX_PACKAGE {
        return Err(Error::Invalid("插件包超过 64 MiB"));
    }
    // 先只读目录尾，避免恶意条目数触发完整索引的大量预分配。
    let count = ZipIterable::try_new(Cursor::new(bytes), Default::default())?.len();
    if count > max_entries {
        return Err(Error::Invalid("插件包条目过多"));
    }
    let mut zip = ZipArchive::new(Cursor::new(bytes))?;
    if zip.len() != count || zip.offset() != 0 {
        return Err(Error::Invalid("插件 ZIP 目录不一致"));
    }
    // 拒绝重名、隐藏、重叠条目以及本地头与中央目录的路径、大小等差异。
    zip.validate_header_consistency()?;
    let mut files = Files::new();
    for index in 0..zip.len() {
        let entry = zip.by_index(index)?;
        let name = entry.name()?.into_owned();
        let attrs = entry.external_attributes();
        let kind = (attrs >> 16) & 0o170000;
        let directory = name.ends_with('/');
        if name.as_bytes() != entry.name_raw()
            || entry.is_symlink()
            || attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
            || (kind != 0 && kind != if directory { 0o040000 } else { 0o100000 })
            || entry.is_dir() != directory
            || !matches!(
                entry.compression(),
                CompressionMethod::Stored | CompressionMethod::Deflated
            )
        {
            return Err(Error::Path(name));
        }
        files::validate_path(name.strip_suffix('/').unwrap_or(&name))?;
        let max = if directory { 0 } else { limit(&name)? };
        let size = entry.size();
        if size > max.min(budget) {
            return Err(Error::Invalid("插件包展开量超限"));
        }
        // 读到 EOF 让 ZIP 校验 CRC；即使声明大小造假也只多读一个字节。
        let mut data = Vec::new();
        entry.take(size + 1).read_to_end(&mut data)?;
        if data.len() as u64 != size {
            return Err(Error::Invalid("插件 ZIP 条目长度不符"));
        }
        budget -= size;
        files.insert(name, data);
    }
    files::check_aliases(&files)?;
    Ok(files)
}
