//! Wide-string registry operations under HKEY_CURRENT_USER.

use crate::Error;
use std::{
    ffi::{OsStr, OsString},
    os::windows::ffi::{OsStrExt, OsStringExt},
};
use windows::{
    Win32::{
        Foundation::{
            ERROR_FILE_NOT_FOUND, ERROR_INVALID_DATA, ERROR_MORE_DATA, ERROR_PATH_NOT_FOUND,
            ERROR_SUCCESS, ERROR_UNSUPPORTED_TYPE, WIN32_ERROR,
        },
        Globalization::{CSTR_EQUAL, CompareStringOrdinal},
        System::Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE,
            RRF_RT_REG_SZ, RegDeleteKeyValueW, RegDeleteKeyW, RegGetValueW, RegOpenKeyExW,
            RegQueryValueExW, RegSetKeyValueW,
        },
    },
    core::{HSTRING, Owned},
};

fn wide_name(name: &str) -> Result<HSTRING, Error> {
    if name.contains('\0') {
        return Err(Error::Check("registry name contains NUL"));
    }
    Ok(HSTRING::from(name))
}

fn deleted(status: WIN32_ERROR) -> Result<bool, Error> {
    if matches!(status, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
        return Ok(false);
    }
    status.ok()?;
    Ok(true)
}

/// A subkey path. Only writing a value creates a missing key.
pub struct CurrentUserKey(HSTRING);

impl CurrentUserKey {
    pub fn new(path: &str) -> Result<Self, Error> {
        if path.is_empty() {
            return Err(Error::Check("expected a current-user registry subkey"));
        }
        Ok(Self(wide_name(path)?))
    }

    fn read_wide(&self, name: &str) -> Result<Option<Vec<u16>>, Error> {
        let name = wide_name(name)?;
        let mut key = HKEY::default();
        // SAFETY: The subkey path is terminated and the handle output is writable.
        let status =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, &self.0, None, KEY_QUERY_VALUE, &mut key) };
        if matches!(status, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
            return Ok(None);
        }
        status.ok()?;
        // SAFETY: Opening the nonempty subkey returned one handle to close with RegCloseKey.
        let key = unsafe { Owned::new(key) };
        let mut kind = REG_VALUE_TYPE::default();
        // Check the stored bytes first. RegGetValueW can supply a missing terminator,
        // and expanding an embedded NUL can hide everything after it.
        let raw = read_wide_data(|data, bytes| {
            // SAFETY: key and name are live, and bytes describes the writable data slice.
            let status = unsafe {
                RegQueryValueExW(
                    *key,
                    &name,
                    None,
                    Some(&mut kind),
                    Some(data.as_mut_ptr().cast()),
                    Some(bytes),
                )
            };
            if matches!(status, ERROR_SUCCESS | ERROR_MORE_DATA)
                && !matches!(kind, REG_SZ | REG_EXPAND_SZ)
            {
                ERROR_UNSUPPORTED_TYPE
            } else {
                status
            }
        })?;
        let Some(mut raw) = raw else { return Ok(None) };
        if raw.pop() != Some(0) || raw.contains(&0) {
            return Ok(None);
        }
        if kind == REG_SZ {
            return Ok(Some(raw));
        }
        let expanded = read_wide_data(|data, bytes| {
            // SAFETY: key and name are live, and bytes describes the writable data slice.
            unsafe {
                RegGetValueW(
                    *key,
                    None,
                    &name,
                    RRF_RT_REG_SZ,
                    None,
                    Some(data.as_mut_ptr().cast()),
                    Some(bytes),
                )
            }
        })?;
        // When expansion shortens the string, Windows may report the original
        // byte count and leave source bytes after the expanded terminator.
        Ok(expanded.and_then(|mut text| {
            let end = text.iter().position(|&unit| unit == 0)?;
            text.truncate(end);
            Some(text)
        }))
    }

    /// Reads a single string, expanding REG_EXPAND_SZ in the current process environment.
    /// Missing, non-string and malformed values have no string representation.
    pub fn read_string(&self, name: &str) -> Result<Option<OsString>, Error> {
        Ok(self.read_wide(name)?.map(|text| OsString::from_wide(&text)))
    }

    /// Compares the complete string using Win32 case-insensitive ordinal equality.
    pub fn string_eq_ignore_case(&self, name: &str, expected: &OsStr) -> Result<bool, Error> {
        let Some(actual) = self.read_wide(name)? else {
            return Ok(false);
        };
        let expected: Vec<_> = expected.encode_wide().collect();
        if actual.len() > i32::MAX as usize || expected.len() > i32::MAX as usize {
            return Err(Error::Check("string exceeds Win32 comparison length"));
        }
        // SAFETY: Both slices are live for their explicit UTF-16 lengths, which fit in i32.
        let result = unsafe { CompareStringOrdinal(&actual, &expected, true) };
        if result.0 == 0 {
            return Err(windows::core::Error::from_thread().into());
        }
        Ok(result == CSTR_EQUAL)
    }

    pub fn set_string(&self, name: &str, value: &OsStr) -> Result<(), Error> {
        let name = wide_name(name)?;
        let mut data: Vec<_> = value.encode_wide().collect();
        if data.contains(&0) {
            return Err(Error::Check("registry string contains NUL"));
        }
        data.push(0);
        let bytes = u32::try_from(size_of_val(data.as_slice()))
            .map_err(|_| Error::Check("REG_SZ exceeds Win32 byte count"))?;
        // SAFETY: Both names stay live, and data owns all bytes including the terminating NUL.
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                &self.0,
                &name,
                REG_SZ.0,
                Some(data.as_ptr().cast()),
                bytes,
            )
        }
        .ok()?;
        Ok(())
    }

    /// Returns whether the value existed.
    pub fn delete_value(&self, name: &str) -> Result<bool, Error> {
        let name = wide_name(name)?;
        // SAFETY: Both NUL-terminated names remain live through the call.
        deleted(unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &self.0, &name) })
    }

    /// Deletes this key and its values if it has no subkeys. Returns whether it existed.
    pub fn delete_leaf(&self) -> Result<bool, Error> {
        // SAFETY: self holds the terminated, nonempty subkey path through the call.
        deleted(unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, &self.0) })
    }
}

fn read_wide_data(
    mut read: impl FnMut(&mut [u16], &mut u32) -> WIN32_ERROR,
) -> Result<Option<Vec<u16>>, Error> {
    let mut buffer = vec![0_u16; 256];
    loop {
        let mut bytes = u32::try_from(size_of_val(buffer.as_slice()))
            .map_err(|_| Error::Check("registry string exceeds Win32 byte count"))?;
        match read(&mut buffer, &mut bytes) {
            ERROR_FILE_NOT_FOUND
            | ERROR_PATH_NOT_FOUND
            | ERROR_UNSUPPORTED_TYPE
            | ERROR_INVALID_DATA => return Ok(None),
            ERROR_MORE_DATA => buffer.resize((bytes as usize).div_ceil(2), 0),
            status => {
                status.ok()?;
                if !bytes.is_multiple_of(2) {
                    return Ok(None);
                }
                buffer.truncate(bytes as usize / 2);
                return Ok(Some(buffer));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        process,
        time::{SystemTime, UNIX_EPOCH},
    };
    use windows::{Win32::Foundation::ERROR_ACCESS_DENIED, core::w};

    #[test]
    fn malformed_stored_commands_can_be_overwritten() -> Result<(), Error> {
        struct Fixture(CurrentUserKey);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = self.0.delete_leaf();
            }
        }
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Fixture(CurrentUserKey::new(&format!(
            r"Software\Island.Test.Malformed.{}.{unique}",
            process::id()
        ))?);
        let key = &fixture.0;
        let command = r#""C:\Program Files\Island.exe""#;
        let encode = |s: &str| {
            s.encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        };
        let missing_nul = encode(command);
        let mut odd = missing_nul.clone();
        odd.push(0);
        let embedded = encode(&format!("{command}\0 --stats\0"));
        for (label, kind, mut data) in [
            ("unterminated", REG_SZ, missing_nul),
            ("odd byte count", REG_SZ, odd),
            ("embedded NUL", REG_SZ, embedded.clone()),
            ("embedded NUL before expansion", REG_EXPAND_SZ, embedded),
        ] {
            let bytes = data.len().try_into().unwrap();
            // A NUL just beyond cbData may be accepted as a terminator by the setter.
            data.extend_from_slice(&[0xff; 4]);
            // SAFETY: The names refer to this private fixture and data covers the supplied byte count.
            unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    &key.0,
                    w!("Command"),
                    kind.0,
                    Some(data.as_ptr().cast()),
                    bytes,
                )
            }
            .ok()?;
            assert_eq!(key.read_string("Command")?, None, "{label}");
            assert!(!key.string_eq_ignore_case("Command", command.as_ref())?);
            key.set_string("Command", command.as_ref())?;
            assert!(key.string_eq_ignore_case("Command", command.as_ref())?);
        }
        assert!(key.delete_leaf()?);
        Ok(())
    }

    #[test]
    fn access_errors_propagate() {
        let error = read_wide_data(|_, _| ERROR_ACCESS_DENIED).unwrap_err();
        assert!(matches!(error, Error::Windows(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult()));
    }
}
