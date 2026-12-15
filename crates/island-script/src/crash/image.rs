//! Match the loader's UTF-16 path against complete Windows path components.
//! Both the spelling used by the supervisor and its canonical target are valid
//! when a shadow directory is reached through a junction.
use super::valid_id;
use std::{ffi::c_void, fs, io, os::windows::ffi::OsStrExt, path::Path};
use windows::{
    Win32::{
        Foundation::HMODULE,
        Globalization::{CSTR_EQUAL, CompareStringOrdinal},
        System::LibraryLoader::{
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            GetModuleFileNameW, GetModuleHandleExW,
        },
    },
    core::PCWSTR,
};

pub(super) const COMPONENT_CAPACITY: usize = 255;

pub(super) fn module_path<'a>(
    address: *const c_void,
    short: &'a mut [u16; 520],
    long: &'a mut [u16; 32768],
) -> Option<&'a [u16]> {
    if address.is_null() {
        return None;
    }
    let mut module = HMODULE::default();
    // windows-result 0.4.1 maps BOOL failure via GetLastError + ErrorInfo::empty.
    // A JIT address miss must not consume the thread's COM IErrorInfo or format it.
    // SAFETY: FROM_ADDRESS treats the pointer as an instruction address rather
    // than a string. UNCHANGED_REFCOUNT borrows the module; no FreeLibrary is due.
    // The Win32 loader can take its own lock. The host holds no lock in the filter.
    let len = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(address.cast()),
            &mut module,
        )
        .ok()?;
        GetModuleFileNameW(Some(module), short) as usize
    };
    if len == 0 {
        return None;
    }
    if len < short.len() {
        return short.get(..len);
    }
    // SAFETY: The short buffer was truncated. Retry the same borrowed HMODULE in
    // the filter's exclusive process-lifetime buffer, without growing the stack.
    let len = unsafe { GetModuleFileNameW(Some(module), long) } as usize;
    if len == 0 || len >= long.len() {
        None
    } else {
        long.get(..len)
    }
}

pub(super) struct ShadowRoot {
    canonical: Vec<u16>,
    supplied: Vec<u16>,
}

impl ShadowRoot {
    pub(super) fn new(path: &Path) -> io::Result<Self> {
        fs::create_dir_all(path)?;
        let wide = |path: &Path| path.as_os_str().encode_wide().collect();
        Ok(Self {
            canonical: wide(&fs::canonicalize(path)?),
            supplied: wide(&std::path::absolute(path)?),
        })
    }

    pub(super) fn matches_directory(&self, path: &Path) -> bool {
        fs::canonicalize(path).is_ok_and(|p| {
            equal(
                &self.canonical,
                &p.as_os_str().encode_wide().collect::<Vec<_>>(),
            )
        })
    }

    pub(super) fn plugin_line<'a>(
        &self,
        path: &[u16],
        out: &'a mut [u8; COMPONENT_CAPACITY + 1],
    ) -> Option<&'a [u8]> {
        let name = plugin_component(&self.canonical, path)
            .or_else(|| plugin_component(&self.supplied, path))?;
        let (id, end) = out.split_at_mut_checked(name.len())?;
        *end.first_mut()? = b'\n';
        for (out, &u) in id.iter_mut().zip(name) {
            *out = u8::try_from(u).ok()?.to_ascii_lowercase();
        }
        if !valid_id(str::from_utf8(id).ok()?) {
            return None;
        }
        out.get(..=name.len())
    }
}

fn equal(left: &[u16], right: &[u16]) -> bool {
    // SAFETY: Both counted slices are borrowed Windows path components or paths,
    // bounded by the Windows long-path limit and within the API's i32 count.
    left.len() == right.len() && unsafe { CompareStringOrdinal(left, right, true) == CSTR_EQUAL }
}

const BACKSLASH: u16 = b'\\' as u16;
const QUESTION: u16 = b'?' as u16;
const DOT: u16 = b'.' as u16;

fn separator(&c: &u16) -> bool {
    c == BACKSLASH || c == b'/' as u16
}

fn volume(path: &[u16]) -> (bool, &[u16]) {
    let rest = match path {
        [BACKSLASH, BACKSLASH, QUESTION | DOT, BACKSLASH, tail @ ..]
        | [BACKSLASH, QUESTION, QUESTION, BACKSLASH, tail @ ..] => tail,
        [a, b, tail @ ..] if separator(a) && separator(b) => return (true, tail),
        _ => return (false, path),
    };
    match rest {
        [u, n, c, slash, tail @ ..]
            if separator(slash) && equal(&[*u, *n, *c], &b"UNC".map(u16::from)) =>
        {
            (true, tail)
        }
        _ => (false, rest),
    }
}

fn components(path: &[u16]) -> impl Iterator<Item = &[u16]> {
    path.split(separator)
        .filter(|s| !s.is_empty() && *s != [DOT])
}

fn plugin_component<'a>(root: &[u16], module: &'a [u16]) -> Option<&'a [u16]> {
    let (root_unc, root) = volume(root);
    let (module_unc, module) = volume(module);
    let mut tail = components(module);
    if root_unc != module_unc
        || !components(root).all(|part| tail.next().is_some_and(|s| equal(s, part)))
    {
        return None;
    }
    let id = tail.next()?;
    // A shadow image is under <plugin>/<generation>/, including nested DLLs.
    // Never attribute a lexical prefix that subsequently escapes its directory.
    let generation = tail.next()?;
    let parent = [DOT; 2];
    let mut files = tail.peekable();
    files.peek()?;
    if generation == parent || files.any(|p| p == parent) {
        return None;
    }
    Some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(root: &str, module: &str) -> Option<String> {
        let root = ShadowRoot {
            supplied: root.encode_utf16().collect(),
            canonical: root.encode_utf16().collect(),
        };
        let path: Vec<_> = module.encode_utf16().collect();
        let mut buffer = [0; COMPONENT_CAPACITY + 1];
        Some(
            str::from_utf8(root.plugin_line(&path, &mut buffer)?)
                .unwrap()
                .to_owned(),
        )
    }

    #[test]
    fn matches_whole_unicode_components_across_dos_and_extended_unc_spellings() {
        for (root, module) in [
            (r"\\?\C:\PRÜF\影子\", r"c:/prüf/影子/Ffi-2/3/lib/m.dll"),
            (r"c:\prüf\影子", r"\??\C:\Prüf\影子\ffi-2\g-8\m.dll"),
            (
                r"\\?\UNC\Server\Share\shadow",
                r"\\server\SHARE\SHADOW\Ffi-2\4\m.dll",
            ),
            (
                r"\\server\share\shadow",
                r"\\?\unc\SERVER\Share\Shadow\ffi-2\4\m.dll",
            ),
        ] {
            assert_eq!(owner(root, module).as_deref(), Some("ffi-2\n"));
        }
        let prefix = r"C:\host\shadow";
        for wrong in [
            r"C:\other\shadow\wrong\3\m.dll",
            r"C:\host\shadow-extra\wrong\3\m.dll",
            r"C:\host\shadow\host\3\m.dll",
            r"C:\host\shadow\m.dll",
            r"C:\host\shadow\wrong\3",
            r"C:\host\shadow\wrong\..\elsewhere\m.dll",
            r"C:\host\shadow\wrong\3\..\..\elsewhere\m.dll",
            r"C:\host\shadow\bad_name\3\m.dll",
            r"C:\host\shadow\插件\3\m.dll",
            r"\\C:\host\shadow\wrong\3\m.dll",
        ] {
            assert_eq!(owner(prefix, wrong), None, "{wrong}");
        }
        let max = "p".repeat(COMPONENT_CAPACITY);
        assert_eq!(
            owner(prefix, &format!(r"{prefix}\{max}\1\m.dll")),
            Some(format!("{max}\n"))
        );
        assert_eq!(owner(prefix, &format!(r"{prefix}\{max}x\1\m.dll")), None);
    }
}
