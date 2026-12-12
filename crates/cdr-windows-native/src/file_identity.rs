use crate::error::{NativeError, api_error};
use std::{
    fs::File,
    os::windows::io::AsRawHandle,
    path::{Path, PathBuf},
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle, GetFinalPathNameByHandleW,
};

/// Returns the NTFS/ReFS kernel file object identity `(volume_serial, file_index)`
/// for an already-opened handle so hardlinks to the same file deduplicate accurately.
pub fn file_object_id(file: &File) -> Result<(u32, u64), NativeError> {
    // SAFETY: BY_HANDLE_FILE_INFORMATION is a plain-old-data Win32 struct.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `file` is a valid open handle and `info` is valid writable storage.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut info) } == 0 {
        return Err(api_error("GetFileInformationByHandle"));
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Ok((info.dwVolumeSerialNumber, index))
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
