use crate::error::{NativeError, api_error};
use std::{
    fs::File,
    os::windows::io::AsRawHandle,
    path::{Path, PathBuf},
};
use windows_sys::Win32::{
    Foundation::{ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, GetLastError},
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ID_INFO, FileIdInfo, GetFileInformationByHandle,
        GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
    },
};

/// Returns the NTFS/ReFS 128-bit kernel file object identity `(volume_serial, file_id_128)`
/// via `GetFileInformationByHandleEx(FileIdInfo)` so hardlinks deduplicate accurately on both
/// NTFS and `ReFS` (falls back to 64-bit `BY_HANDLE_FILE_INFORMATION` only on filesystems where
/// `FileIdInfo` is unsupported).
pub fn file_object_id(file: &File) -> Result<(u64, [u8; 16]), NativeError> {
    // SAFETY: FILE_ID_INFO is a plain-old-data Win32 struct.
    let mut info: FILE_ID_INFO = unsafe { std::mem::zeroed() };
    let size = u32::try_from(std::mem::size_of::<FILE_ID_INFO>())
        .map_err(|_| NativeError::InvalidInput("FILE_ID_INFO size exceeds u32".into()))?;
    // SAFETY: `file` is a valid open handle and `info` is valid writable storage of `size` bytes.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&raw mut info).cast(),
            size,
        )
    };
    if ok != 0 {
        return Ok((info.VolumeSerialNumber, info.FileId.Identifier));
    }
    // SAFETY: GetLastError has no safety preconditions.
    let last_err = unsafe { GetLastError() };
    if last_err != ERROR_INVALID_PARAMETER && last_err != ERROR_NOT_SUPPORTED {
        return Err(api_error("GetFileInformationByHandleEx(FileIdInfo)"));
    }
    // SAFETY: BY_HANDLE_FILE_INFORMATION is a plain-old-data Win32 struct.
    let mut legacy: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `file` is a valid open handle and `legacy` is valid writable storage.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut legacy) } == 0 {
        return Err(api_error("GetFileInformationByHandle"));
    }
    let mut id = [0_u8; 16];
    id[..4].copy_from_slice(&legacy.nFileIndexLow.to_le_bytes());
    id[4..8].copy_from_slice(&legacy.nFileIndexHigh.to_le_bytes());
    Ok((u64::from(legacy.dwVolumeSerialNumber), id))
}

/// Resolve the retained object, not a second lookup of its mutable input path.
/// Call inside the owned filesystem probe because normalization can perform I/O.
pub fn resolved_file_path(file: &File) -> Result<PathBuf, NativeError> {
    let mut buffer = vec![0_u16; 32_768];
    // SAFETY: the live File and bounded writable UTF-16 output remain valid.
    let count =
        unsafe { GetFinalPathNameByHandleW(file.as_raw_handle(), buffer.as_mut_ptr(), 32_768, 0) };
    if count == 0 {
        return Err(api_error("GetFinalPathNameByHandleW(lease)"));
    }
    if count >= 32_768 {
        return Err(NativeError::InvalidInput(
            "resolved artifact path too long".into(),
        ));
    }
    let value = String::from_utf16(&buffer[..count as usize])
        .map_err(|_| NativeError::InvalidInput("artifact path is not valid Unicode".into()))?;
    Ok(PathBuf::from(without_extended_prefix(&value)))
}

fn without_extended_prefix(value: &str) -> String {
    if let Some(unc) = value.strip_prefix("\\\\?\\UNC\\") {
        format!("\\\\{unc}")
    } else {
        value.strip_prefix("\\\\?\\").unwrap_or(value).to_owned()
    }
}

/// Compare already resolved OS paths without starting any filesystem observation.
#[must_use]
pub fn same_resolved_path(left: &Path, right: &Path) -> bool {
    without_extended_prefix(&left.to_string_lossy())
        .replace('/', "\\")
        .eq_ignore_ascii_case(&without_extended_prefix(&right.to_string_lossy()).replace('/', "\\"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardlinks_share_file_object_id_and_distinct_files_differ() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.bin");
        let b = dir.path().join("b.bin");
        let c = dir.path().join("c.bin");
        std::fs::write(&a, b"payload").unwrap();
        std::fs::hard_link(&a, &b).unwrap();
        std::fs::write(&c, b"payload").unwrap();

        let id_a = file_object_id(&File::open(&a).unwrap()).unwrap();
        let id_b = file_object_id(&File::open(&b).unwrap()).unwrap();
        let id_c = file_object_id(&File::open(&c).unwrap()).unwrap();
        assert_eq!(id_a, id_b);
        assert_ne!(id_a, id_c);
    }
}
