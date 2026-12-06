use std::ffi::{CStr, c_char, c_void};
use std::path::Path;

use anyhow::{Result, ensure};

pub(super) struct Library(*mut c_void);

#[cfg(unix)]
mod platform {
    use std::ffi::{CString, c_int};
    use std::os::unix::ffi::OsStrExt;

    use super::*;

    #[cfg_attr(target_os = "linux", link(name = "dl"))]
    unsafe extern "C" {
        fn dlopen(path: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlerror() -> *const c_char;
        fn dlclose(handle: *mut c_void) -> c_int;
    }

    impl Library {
        pub(in crate::extensions::library::ffi) fn open(path: &Path) -> Result<Self> {
            let path = CString::new(path.as_os_str().as_bytes())?;
            #[cfg(target_os = "macos")]
            let flags = 2 | 4; // RTLD_NOW | RTLD_LOCAL
            #[cfg(not(target_os = "macos"))]
            let flags = 2; // RTLD_NOW (RTLD_LOCAL is the default).
            let handle = unsafe { dlopen(path.as_ptr(), flags) };
            ensure!(!handle.is_null(), "{}", last_error());
            Ok(Self(handle))
        }

        pub(in crate::extensions::library::ffi) fn symbol(&self, name: &CStr) -> Result<*mut c_void> {
            let symbol = unsafe { dlsym(self.0, name.as_ptr()) };
            ensure!(!symbol.is_null(), "missing ABI symbol {}: {}", name.to_string_lossy(), last_error());
            Ok(symbol)
        }
    }

    impl Drop for Library {
        fn drop(&mut self) {
            unsafe { dlclose(self.0) };
        }
    }

    fn last_error() -> String {
        let error = unsafe { dlerror() };
        if error.is_null() {
            return "dynamic loader returned no details".into();
        }
        unsafe { CStr::from_ptr(error) }.to_string_lossy().into_owned()
    }
}

#[cfg(windows)]
mod platform {
    use std::io;
    use std::os::windows::ffi::OsStrExt;

    use super::*;

    const LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR: u32 = 0x100;
    const LOAD_LIBRARY_SEARCH_DEFAULT_DIRS: u32 = 0x1000;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(path: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn FreeLibrary(handle: *mut c_void) -> i32;
    }

    impl Library {
        pub(in crate::extensions::library::ffi) fn open(path: &Path) -> Result<Self> {
            let mut path: Vec<u16> = path.as_os_str().encode_wide().collect();
            ensure!(!path.contains(&0), "library path contains a NUL character");
            path.push(0);
            // The host canonicalized the selected path before loading it.
            let flags = LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS;
            let handle = unsafe { LoadLibraryExW(path.as_ptr(), std::ptr::null_mut(), flags) };
            ensure!(!handle.is_null(), "{}", io::Error::last_os_error());
            Ok(Self(handle))
        }

        pub(in crate::extensions::library::ffi) fn symbol(&self, name: &CStr) -> Result<*mut c_void> {
            let symbol = unsafe { GetProcAddress(self.0, name.as_ptr()) };
            ensure!(!symbol.is_null(), "missing ABI symbol {}: {}", name.to_string_lossy(), io::Error::last_os_error());
            Ok(symbol)
        }
    }

    impl Drop for Library {
        fn drop(&mut self) {
            unsafe { FreeLibrary(self.0) };
        }
    }
}
