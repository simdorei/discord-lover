//! Copy access rules to an empty staged file before it receives secret contents.

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    GetNamedSecurityInfoW, SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows_sys::Win32::Security::{
    CreateWellKnownSid, DACL_SECURITY_INFORMATION, EqualSid, GetSecurityDescriptorControl,
    GetTokenInformation, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED, SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER,
    TokenUser, UNPROTECTED_DACL_SECURITY_INFORMATION, WinBuiltinAdministratorsSid,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::UI::Shell::{FOLDERID_RoamingAppData, SHGetKnownFolderPath};

use crate::error::{NativeError, api_error};

struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: GetNamedSecurityInfoW allocated this descriptor with LocalAlloc.
        // Its borrowed DACL is no longer used and this owner frees it exactly once.
        unsafe { LocalFree(self.0) };
    }
}

pub fn copy_file_access_rules(source: &Path, destination: &Path) -> Result<(), NativeError> {
    let source = wide_path(source)?;
    let destination = wide_path(destination)?;
    let mut descriptor = null_mut();
    let mut dacl = null_mut();
    // SAFETY: Paths are NUL-terminated; output pointers refer to live local storage.
    // Unrequested security fields are null. The returned allocation is owned below.
    let result = unsafe {
        GetNamedSecurityInfoW(
            source.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &raw mut dacl,
            null_mut(),
            &raw mut descriptor,
        )
    };
    check(result, "GetNamedSecurityInfoW")?;
    let descriptor = Descriptor(descriptor);
    let mut control = 0;
    let mut revision = 0;
    // SAFETY: The descriptor remains allocated; outputs are valid local variables.
    if unsafe { GetSecurityDescriptorControl(descriptor.0, &raw mut control, &raw mut revision) }
        == 0
    {
        return Err(api_error("GetSecurityDescriptorControl"));
    }
    let inheritance = if control & SE_DACL_PROTECTED != 0 {
        PROTECTED_DACL_SECURITY_INFORMATION
    } else {
        UNPROTECTED_DACL_SECURITY_INFORMATION
    };
    // SAFETY: The destination path and descriptor-backed DACL remain alive during
    // this call. Only the DACL and its inheritance flag are changed on the staged file.
    let result = unsafe {
        SetNamedSecurityInfoW(
            destination.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | inheritance,
            null_mut(),
            null_mut(),
            dacl,
            null_mut(),
        )
    };
    check(result, "SetNamedSecurityInfoW")
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: OpenProcessToken returned this owned kernel handle.
            unsafe { CloseHandle(self.0) };
        }
    }
}

struct CoTaskMem(*mut u16);

impl Drop for CoTaskMem {
    fn drop(&mut self) {
        // SAFETY: SHGetKnownFolderPath allocated `self.0` with CoTaskMemAlloc.
        unsafe { CoTaskMemFree(self.0.cast()) };
    }
}

/// Query the real Windows OS `FOLDERID_RoamingAppData` known folder directly
/// from Shell32 without trusting process environment variables.
pub fn roaming_appdata_known_folder() -> Result<PathBuf, NativeError> {
    let mut raw: *mut u16 = null_mut();
    let folder_id = FOLDERID_RoamingAppData;
    // SAFETY: `folder_id` is a valid local GUID and `raw` is a writable pointer.
    let hr = unsafe { SHGetKnownFolderPath(&raw const folder_id, 0, null_mut(), &raw mut raw) };
    if hr != 0 || raw.is_null() {
        return Err(NativeError::Api {
            operation: "SHGetKnownFolderPath(FOLDERID_RoamingAppData)",
            source: std::io::Error::from_raw_os_error(hr),
        });
    }
    let _guard = CoTaskMem(raw);
    let mut len = 0usize;
    // SAFETY: SHGetKnownFolderPath guarantees a NUL-terminated UTF-16 string.
    while unsafe { *raw.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `raw` is valid for `len` u16 elements while `_guard` is alive.
    let slice = unsafe { std::slice::from_raw_parts(raw, len) };
    Ok(PathBuf::from(OsString::from_wide(slice)))
}

/// Verify via Win32 security descriptors that `path` is owned by the current process user SID
/// (or optionally `BUILTIN\Administrators`, used strictly for elevated installs inside the OS
/// `FOLDERID_RoamingAppData` folder).
pub fn is_trusted_user_directory(
    path: &Path,
    allow_administrators_owner: bool,
) -> Result<bool, NativeError> {
    let wide = wide_path(path)?;
    let mut owner_sid = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: `wide` is NUL-terminated and output pointers refer to live local storage.
    let result = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &raw mut owner_sid,
            null_mut(),
            null_mut(),
            null_mut(),
            &raw mut descriptor,
        )
    };
    check(result, "GetNamedSecurityInfoW(OWNER)")?;
    let _descriptor = Descriptor(descriptor);
    if owner_sid.is_null() {
        return Ok(false);
    }

    let mut token: HANDLE = null_mut();
    // SAFETY: GetCurrentProcess() returns a valid pseudo-handle; `token` receives an owned handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) } == 0 {
        return Err(api_error("OpenProcessToken"));
    }
    let token = OwnedHandle(token);
    let mut needed = 0_u32;
    // SAFETY: Size query with null buffer is documented to populate `needed`.
    unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &raw mut needed) };
    if needed == 0 || needed > 65_536 {
        return Err(api_error("GetTokenInformation(TokenUser, size)"));
    }
    let words = (needed as usize).div_ceil(std::mem::size_of::<usize>());
    let mut storage = vec![0_usize; words];
    // SAFETY: `storage` is usize-aligned and at least `needed` bytes long.
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            storage.as_mut_ptr().cast(),
            needed,
            &raw mut needed,
        )
    } == 0
    {
        return Err(api_error("GetTokenInformation(TokenUser)"));
    }
    // SAFETY: GetTokenInformation(TokenUser) populated a valid TOKEN_USER header at storage start.
    let user_sid = unsafe { (*(storage.as_ptr().cast::<TOKEN_USER>())).User.Sid };
    // SAFETY: Both SID pointers remain valid while `_descriptor` and `storage` live.
    if !user_sid.is_null() && unsafe { EqualSid(owner_sid, user_sid) } != 0 {
        return Ok(true);
    }

    if allow_administrators_owner {
        let mut admin_sid = vec![0_u8; SECURITY_MAX_SID_SIZE as usize];
        let mut admin_len = u32::try_from(admin_sid.len()).unwrap_or(SECURITY_MAX_SID_SIZE);
        // SAFETY: `admin_sid` is sized to SECURITY_MAX_SID_SIZE.
        if unsafe {
            CreateWellKnownSid(
                WinBuiltinAdministratorsSid,
                null_mut(),
                admin_sid.as_mut_ptr().cast(),
                &raw mut admin_len,
            )
        } != 0
        {
            // SAFETY: Both SIDs are valid while `_descriptor` and `admin_sid` live.
            if unsafe { EqualSid(owner_sid, admin_sid.as_mut_ptr().cast()) } != 0 {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn check(code: u32, operation: &'static str) -> Result<(), NativeError> {
    if code == 0 {
        return Ok(());
    }
    Err(NativeError::Api {
        operation,
        source: std::io::Error::from_raw_os_error(code.cast_signed()),
    })
}

fn wide_path(path: &Path) -> Result<Vec<u16>, NativeError> {
    let mut path: Vec<_> = path.as_os_str().encode_wide().collect();
    if path.contains(&0) {
        return Err(NativeError::InteriorNul("file path"));
    }
    path.push(0);
    Ok(path)
}
