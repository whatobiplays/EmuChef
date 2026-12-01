//! Resolves the account locations the Engine trusts for durable state.

use std::{io, path::PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AccountDirectories {
    pub(super) home: PathBuf,
    pub(super) local_app_data: Option<PathBuf>,
    pub(super) roaming_app_data: Option<PathBuf>,
}

impl AccountDirectories {
    pub(super) fn xdg_directory(variable: &str) -> Option<PathBuf> {
        #[cfg(test)]
        if std::env::var_os("EMUCHEF_ENGINE_TEST_ACCOUNT_HOME").is_none() {
            return None;
        }
        std::env::var_os(variable)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
    }

    pub(super) fn current() -> io::Result<Self> {
        #[cfg(test)]
        {
            static ACCOUNT: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
            let home = std::env::var_os("EMUCHEF_ENGINE_TEST_ACCOUNT_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    ACCOUNT
                        .get_or_init(|| {
                            tempfile::tempdir().expect("create isolated Engine test account")
                        })
                        .path()
                        .to_owned()
                });
            return Ok(Self {
                local_app_data: Some(home.join("local-app-data")),
                roaming_app_data: Some(home.join("roaming-app-data")),
                home,
            });
        }
        #[cfg(not(test))]
        Self::from_os()
    }

    #[cfg(unix)]
    fn from_os() -> io::Result<Self> {
        use std::{ffi::CStr, os::unix::ffi::OsStrExt};

        let uid = unsafe { libc::geteuid() };
        let mut size = 16 * 1024;
        loop {
            let mut buffer = vec![0_u8; size];
            let mut passwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
            let mut result = std::ptr::null_mut();
            // The reentrant lookup keeps the returned strings in this buffer.
            let status = unsafe {
                libc::getpwuid_r(
                    uid,
                    passwd.as_mut_ptr(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    &mut result,
                )
            };
            if status == libc::ERANGE && size < 1024 * 1024 {
                size *= 2;
                continue;
            }
            if status != 0 {
                return Err(io::Error::from_raw_os_error(status));
            }
            if result.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "effective UID has no account record",
                ));
            }
            let home = unsafe { (*result).pw_dir };
            if home.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "account record has no home directory",
                ));
            }
            let bytes = unsafe { CStr::from_ptr(home) }.to_bytes();
            let home = PathBuf::from(std::ffi::OsStr::from_bytes(bytes));
            if !home.is_absolute() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "account home must be absolute",
                ));
            }
            return Ok(Self {
                home,
                local_app_data: None,
                roaming_app_data: None,
            });
        }
    }

    #[cfg(windows)]
    fn from_os() -> io::Result<Self> {
        use std::os::windows::io::AsRawHandle;
        let token = process_account_token()?;
        let token = token.as_raw_handle();
        Ok(Self {
            home: known_folder(
                FolderId(
                    0x5e6c858f,
                    0x0e22,
                    0x4760,
                    [0x9a, 0xfe, 0xea, 0x33, 0x17, 0xb6, 0x71, 0x73],
                ),
                token,
            )?,
            local_app_data: Some(known_folder(
                FolderId(
                    0xf1b32785,
                    0x6fba,
                    0x4fcf,
                    [0x9d, 0x55, 0x7b, 0x8e, 0x7f, 0x15, 0x70, 0x91],
                ),
                token,
            )?),
            roaming_app_data: Some(known_folder(
                FolderId(
                    0x3eb685db,
                    0x65f9,
                    0x4cf6,
                    [0xa0, 0x3a, 0xe3, 0xef, 0x65, 0x72, 0x9f, 0x3d],
                ),
                token,
            )?),
        })
    }

    #[cfg(not(any(unix, windows)))]
    fn from_os() -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(windows)]
#[repr(C)]
struct FolderId(u32, u16, u16, [u8; 8]);

#[cfg(windows)]
fn process_account_token() -> io::Result<std::os::windows::io::OwnedHandle> {
    use std::{
        os::windows::io::{FromRawHandle, OwnedHandle, RawHandle},
        ptr,
    };
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> RawHandle;
    }
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(process: RawHandle, access: u32, token: *mut RawHandle) -> i32;
    }
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_IMPERSONATE: u32 = 0x0004;
    const TOKEN_DUPLICATE: u32 = 0x0002;
    let mut token = ptr::null_mut();
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_IMPERSONATE | TOKEN_DUPLICATE,
            &mut token,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(token) })
}

#[cfg(windows)]
fn known_folder(id: FolderId, token: std::os::windows::io::RawHandle) -> io::Result<PathBuf> {
    use std::{
        ffi::{c_void, OsString},
        os::windows::ffi::OsStringExt,
        ptr,
    };

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(
            id: *const FolderId,
            flags: u32,
            token: *mut c_void,
            path: *mut *mut u16,
        ) -> i32;
    }
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoTaskMemFree(memory: *mut c_void);
    }

    let mut path = ptr::null_mut();
    // Resolve the account's configured location even when the folder does not exist yet.
    const DONT_VERIFY: u32 = 0x4000;
    let status = unsafe { SHGetKnownFolderPath(&id, DONT_VERIFY, token, &mut path) };
    let result = if status < 0 || path.is_null() {
        Err(io::Error::other(format!(
            "account folder lookup failed ({status:#x})"
        )))
    } else {
        let mut len = 0;
        while unsafe { *path.add(len) } != 0 {
            len += 1;
        }
        let value = PathBuf::from(OsString::from_wide(unsafe {
            std::slice::from_raw_parts(path, len)
        }));
        if value.is_absolute() {
            Ok(value)
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "account folder must be absolute",
            ))
        }
    };
    unsafe { CoTaskMemFree(path.cast()) };
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn os_account_locations_ignore_invocation_environment() {
        if let Some(report) = std::env::var_os("EMUCHEF_ENGINE_TEST_ACCOUNT_REPORT") {
            let account = AccountDirectories::from_os().expect("resolve account in child");
            std::fs::write(report, format!("{account:?}")).expect("report resolved account");
            return;
        }
        let temp = tempfile::tempdir().expect("temporary invocation paths");
        let expected = format!(
            "{:?}",
            AccountDirectories::from_os().expect("resolve OS account")
        );
        for invocation in ["first", "second"] {
            let dir = temp.path().join(invocation);
            std::fs::create_dir(&dir).unwrap();
            let report = dir.join("account");
            let mut child = Command::new(std::env::current_exe().unwrap());
            child.args([
                "--exact",
                "engine::account::tests::os_account_locations_ignore_invocation_environment",
            ]);
            child.env("EMUCHEF_ENGINE_TEST_ACCOUNT_REPORT", &report);
            for variable in [
                "HOME",
                "USERPROFILE",
                "LOCALAPPDATA",
                "APPDATA",
                "XDG_STATE_HOME",
                "XDG_DATA_HOME",
            ] {
                child.env(variable, dir.join(variable));
            }
            assert!(child.status().unwrap().success());
            assert_eq!(std::fs::read_to_string(report).unwrap(), expected);
        }
    }
}
