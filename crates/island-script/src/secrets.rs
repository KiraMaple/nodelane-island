//! Generic credentials belong to the current Windows user and stay on this machine.
use mlua::{ExternalResult, Lua, LuaString, Table};
use std::{
    collections::BTreeMap,
    fmt::Write,
    io,
    os::windows::ffi::OsStrExt,
    path::Path,
    ptr, slice,
    sync::{Arc, RwLock},
};
use windows::{
    Win32::{
        Foundation::ERROR_NOT_FOUND,
        Security::Credentials::{
            CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
            CREDENTIALW, CredDeleteW, CredEnumerateW, CredFree, CredReadW, CredWriteW,
        },
        Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash},
    },
    core::{HSTRING, PWSTR},
};

struct Allocation<T>(*mut T);

impl<T> Drop for Allocation<T> {
    fn drop(&mut self) {
        // SAFETY: Only a successful CredReadW or CredEnumerateW creates this owner.
        unsafe { CredFree(self.0.cast()) };
    }
}

#[derive(Clone)]
pub struct Credentials {
    prefix: String,
    generation: Option<Arc<crate::GenerationState>>,
}

// 直接访问和跨存储提交共用这把锁，避免其他 VM 在回滚前读到临时值或覆盖回滚目标。
static ACCESS: RwLock<()> = RwLock::new(());

#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    #[error("plugin generation has ended")]
    Retired,
    #[error("invalid credential namespace")]
    Namespace,
    #[error("expected a nonempty credential slot without NUL")]
    Slot,
    #[error("credential exceeds the CredMan blob limit")]
    TooLong,
    #[error(transparent)]
    Windows(#[from] windows::core::Error),
    #[error("credential target is not valid UTF-16")]
    TargetName,
    #[error("credential rollback failed: {0}")]
    Rollback(Box<CredentialError>),
}

type Result<T> = std::result::Result<T, CredentialError>;

impl Credentials {
    pub fn for_plugin(spec: &crate::PluginSpec) -> Result<Self> {
        Self::with_prefix(&spec.origin, &spec.id)
    }

    pub fn file_origin(source: &Path) -> io::Result<Arc<str>> {
        // 路径而非内容标识用户插件：原地热更保留凭据，换目录的同名插件不能接管。
        // 用稳定的 UTF-16LE 摘要避免 CredMan 目标名长度、大小写折叠和路径分隔符歧义。
        let path: Vec<_> = std::path::absolute(source)?
            .as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect();
        Self::origin("Island-file-", &path)
    }

    pub(crate) fn managed_origin(key: &str) -> io::Result<Arc<str>> {
        // 摘要还避免了 CredMan 忽略大小写后两个不同公钥共用凭据。
        Self::origin(crate::managed::ORIGIN, key.as_bytes())
    }

    fn origin(prefix: &str, bytes: &[u8]) -> io::Result<Arc<str>> {
        let mut digest = [0; 32];
        // SAFETY: Windows 11 提供 SHA-256 伪句柄，输入和定长输出在同步调用期间均有效。
        unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, bytes, &mut digest) }
            .ok()
            .map_err(io::Error::other)?;
        let mut origin = String::from(prefix);
        for byte in digest {
            write!(origin, "{byte:02x}").expect("写入 String 不会失败");
        }
        Ok(origin.into())
    }

    pub fn with_prefix(prefix: &str, plugin: &str) -> Result<Self> {
        if prefix.is_empty() || prefix.contains([':', '*', '\0']) || !crate::crash::valid_id(plugin)
        {
            return Err(CredentialError::Namespace);
        }
        Ok(Self {
            prefix: format!("{prefix}:{plugin}:"),
            generation: None,
        })
    }

    pub(crate) fn lua_table(
        &self,
        lua: &Lua,
        generation: &Arc<crate::GenerationState>,
    ) -> mlua::Result<Table> {
        // 只有 VM 的直连接口随代次撤销；离线编辑及事务回滚必须仍能访问同一批槽。
        let mut store = self.clone();
        store.generation = Some(generation.clone());
        table(lua, store)
    }

    fn check_generation(&self) -> Result<()> {
        // 必须在 ACCESS 锁内复核，避免等待锁期间已换代的旧 VM 覆盖新值。
        if self.generation.as_ref().is_some_and(|g| !g.is_active()) {
            return Err(CredentialError::Retired);
        }
        Ok(())
    }

    /// Resolve the slot declared by a managed secret_ref, including the empty default.
    pub fn setting_slot(spec: &crate::PluginSpec, key: &str) -> Option<String> {
        let declaration = spec.schema.get(key)?;
        let value = crate::setting_from_toml(spec.settings.get(key)?);
        declaration.secret_slot(key, &value).map(str::to_owned)
    }

    fn target(&self, slot: &str) -> Result<HSTRING> {
        self.check_generation()?;
        if slot.is_empty() || slot.contains('\0') {
            return Err(CredentialError::Slot);
        }
        Ok(format!("{}{slot}", self.prefix).into())
    }

    fn read(&self, slot: &str) -> Result<Option<Allocation<CREDENTIALW>>> {
        let target = self.target(slot)?;
        let mut credential = ptr::null_mut();
        // SAFETY: The target is terminated and Windows fills the out pointer on success.
        match unsafe { CredReadW(&target, CRED_TYPE_GENERIC, None, &mut credential) } {
            Ok(()) => Ok(Some(Allocation(credential))),
            Err(e) if e.code() == ERROR_NOT_FOUND.to_hresult() => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn get(&self, slot: &str) -> Result<Option<Vec<u8>>> {
        let _guard = ACCESS.read().expect("credential access");
        self.bytes(slot)
    }

    fn bytes(&self, slot: &str) -> Result<Option<Vec<u8>>> {
        let Some(credential) = self.read(slot)? else {
            return Ok(None);
        };
        // SAFETY: This successful CredReadW allocation owns the structure and its blob.
        let entry = unsafe { &*credential.0 };
        let bytes = if entry.CredentialBlobSize == 0 {
            &[]
        } else {
            // SAFETY: CredMan supplies this many initialized bytes, live until CredFree.
            unsafe {
                slice::from_raw_parts(entry.CredentialBlob, entry.CredentialBlobSize as usize)
            }
        };
        Ok(Some(bytes.to_vec()))
    }

    pub fn set(&self, slot: &str, bytes: &[u8]) -> Result<()> {
        let _guard = ACCESS.write().expect("credential access");
        self.write(slot, bytes)
    }

    fn write(&self, slot: &str, bytes: &[u8]) -> Result<()> {
        let target = self.target(slot)?;
        let size = bytes.len();
        if size > CRED_MAX_CREDENTIAL_BLOB_SIZE as usize {
            return Err(CredentialError::TooLong);
        }
        let entry = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            TargetName: PWSTR(target.as_ptr().cast_mut()),
            CredentialBlob: bytes.as_ptr().cast_mut(),
            CredentialBlobSize: size as u32,
            ..Default::default()
        };
        // SAFETY: CredWriteW only reads the target and the counted blob during this call.
        Ok(unsafe { CredWriteW(&entry, 0) }?)
    }

    pub fn has(&self, slot: &str) -> Result<bool> {
        let _guard = ACCESS.read().expect("credential access");
        Ok(self.read(slot)?.is_some())
    }

    pub fn delete(&self, slot: &str) -> Result<bool> {
        let _guard = ACCESS.write().expect("credential access");
        self.erase(slot)
    }

    fn erase(&self, slot: &str) -> Result<bool> {
        let target = self.target(slot)?;
        // SAFETY: The terminated target stays valid for this call.
        match unsafe { CredDeleteW(&target, CRED_TYPE_GENERIC, None) } {
            Ok(()) => Ok(true),
            Err(e) if e.code() == ERROR_NOT_FOUND.to_hresult() => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    fn replace(&self, slot: &str, bytes: Option<&[u8]>) -> Result<()> {
        match bytes {
            Some(bytes) => self.write(slot, bytes),
            None => self.erase(slot).map(drop),
        }
    }

    /// 最后一步只发布已校验的文件，不可重入凭据库。写槽或发布失败时逆序恢复所有已改槽。
    pub fn commit<E: From<CredentialError>>(
        &self,
        changes: &BTreeMap<String, Option<Vec<u8>>>,
        publish: impl FnOnce() -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        if changes.is_empty() {
            return publish();
        }
        let _guard = ACCESS.write().expect("credential access");
        let mut saved = Vec::new();
        let result = (|| {
            for (slot, value) in changes {
                let previous = self.bytes(slot)?;
                self.replace(slot, value.as_deref())?;
                saved.push((slot, previous));
            }
            publish()
        })();
        if result.is_err() {
            let mut failed = None;
            for (slot, old) in saved.into_iter().rev() {
                if let Err(error) = self.replace(slot, old.as_deref()) {
                    failed = Some(error);
                }
            }
            if let Some(error) = failed {
                return Err(CredentialError::Rollback(Box::new(error)).into());
            }
        }
        result
    }

    fn timestamp(&self, slot: &str) -> Result<Option<u64>> {
        Ok(self.read(slot)?.map(|entry| {
            // SAFETY: CredReadW 成功后结构体由 entry 持有，仅读出最后写入时间。
            let time = unsafe { (*entry.0).LastWritten };
            (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
        }))
    }

    /// 撤销期限内只记版本，不留密钥副本。槽被重新写入后旧删除请求自动失效。
    pub fn revision(&self, slot: &str) -> Result<Option<u64>> {
        let _guard = ACCESS.read().expect("credential access");
        self.timestamp(slot)
    }

    pub fn delete_if_current(&self, slot: &str, revision: u64) -> Result<bool> {
        let _guard = ACCESS.write().expect("credential access");
        if self.timestamp(slot)? != Some(revision) {
            return Ok(false);
        }
        self.erase(slot)
    }

    pub fn list(&self) -> Result<Vec<String>> {
        let _guard = ACCESS.read().expect("credential access");
        self.check_generation()?;
        let filter = HSTRING::from(format!("{}*", self.prefix));
        let (mut count, mut entries) = (0, ptr::null_mut());
        // SAFETY: The filter is terminated. Both writable out parameters live through the call.
        match unsafe { CredEnumerateW(&filter, None, &mut count, &mut entries) } {
            Err(e) if e.code() == ERROR_NOT_FOUND.to_hresult() => return Ok(Vec::new()),
            result => result?,
        }
        let allocation = Allocation(entries);
        let mut slots = Vec::new();
        for i in 0..count as usize {
            // SAFETY: CredEnumerateW returns count pointers in one allocation. Each entry
            // owns a terminated TargetName. Only names, never blobs, leave this enumeration.
            let entry = unsafe { &**allocation.0.add(i) };
            if entry.Type == CRED_TYPE_GENERIC {
                // SAFETY: The entry still belongs to the live enumeration allocation.
                let name = unsafe { entry.TargetName.to_string() }
                    .map_err(|_| CredentialError::TargetName)?;
                if let Some(slot) = name.strip_prefix(&self.prefix) {
                    slots.push(slot.to_owned());
                }
            }
        }
        slots.sort_unstable();
        Ok(slots)
    }
}

fn table(lua: &Lua, store: Credentials) -> mlua::Result<Table> {
    let secrets = lua.create_table()?;
    let s = store.clone();
    secrets.set(
        "get",
        lua.create_function(move |lua, slot: String| {
            s.get(&slot)
                .into_lua_err()?
                .map(|bytes| lua.create_string(bytes))
                .transpose()
        })?,
    )?;
    let s = store.clone();
    secrets.set(
        "has",
        lua.create_function(move |_, slot: String| s.has(&slot).into_lua_err())?,
    )?;
    let s = store.clone();
    secrets.set(
        "set",
        lua.create_function(move |_, (slot, value): (String, LuaString)| {
            s.set(&slot, &value.as_bytes()).into_lua_err()
        })?,
    )?;
    let s = store.clone();
    secrets.set(
        "delete",
        lua.create_function(move |_, slot: String| s.delete(&slot).into_lua_err())?,
    )?;
    secrets.set(
        "list",
        lua.create_function(move |_, ()| store.list().into_lua_err())?,
    )?;
    Ok(secrets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn lua_credentials_are_local_to_the_plugin_and_leave_no_entries() -> mlua::Result<()> {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let prefix = format!("IslandTest-{}-{nonce}", std::process::id());
        struct Cleanup(String);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                for id in ["a", "ab"] {
                    let store = Credentials::with_prefix(&self.0, id).unwrap();
                    for slot in store.list().unwrap() {
                        store.delete(&slot).unwrap();
                    }
                }
            }
        }
        let _cleanup = Cleanup(prefix.clone());
        // 第二个槽超限时，第一个槽已写入；必须在释放写锁前恢复初值，且不能发布文件。
        let store = Credentials::with_prefix(&prefix, "a").unwrap();
        store.set("first", b"old").unwrap();
        let changes = BTreeMap::from([
            ("first".into(), Some(b"new".to_vec())),
            (
                "last".into(),
                Some(vec![0; CRED_MAX_CREDENTIAL_BLOB_SIZE as usize + 1]),
            ),
        ]);
        let failed: Result<()> = store.commit(&changes, || panic!("invalid batch was published"));
        assert!(matches!(failed, Err(CredentialError::TooLong)));
        assert_eq!(store.get("first").unwrap().unwrap(), b"old");
        let old = store.revision("first").unwrap().unwrap();
        store.set("first", b"replacement").unwrap();
        assert!(!store.delete_if_current("first", old).unwrap());
        assert!(store.delete("first").unwrap());
        let lua = Lua::new();
        for (name, id) in [("a", "a"), ("b", "ab")] {
            let store = Credentials::with_prefix(&prefix, id).unwrap();
            lua.globals().set(name, table(&lua, store)?)?;
        }
        lua.load(
            r#"
            local slot, secret = "账户:测试", "bytes\0\255"
            assert(#a.list() == 0 and #b.list() == 0)
            a.set(slot, secret)
            assert(a.has(slot) and a.get(slot) == secret and a.list()[1] == slot)
            assert(not b.has(slot) and b.get(slot) == nil and #b.list() == 0)
            b.set(slot, "separate")
            a.set(slot, "")
            assert(a.get(slot) == "" and b.get(slot) == "separate")
            assert(not pcall(a.set, "bad\0slot", secret))
            assert(a.delete(slot) and not a.delete(slot))
            assert(not a.has(slot) and b.delete(slot))
            assert(#a.list() == 0 and #b.list() == 0)
        "#,
        )
        .exec()
    }
}
