//! Publication of an already synced file or directory under a sibling name.
use std::{fs, io, path::Path};

pub fn persist_rename(from: &Path, to: &Path) -> io::Result<()> {
    let directory = to.parent().ok_or(io::ErrorKind::InvalidInput)?;
    if from.parent() != Some(directory) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    platform_rename(from, to, directory)
}

#[cfg(unix)]
fn platform_rename(from: &Path, to: &Path, directory: &Path) -> io::Result<()> {
    let parent = fs::File::open(directory)?;
    fs::rename(from, to)?;
    parent.sync_all()
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn platform_rename(from: &Path, to: &Path, directory: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    let parent = fs::canonicalize(directory)?;
    let wide = |path: &Path| -> io::Result<Vec<u16>> {
        let full = parent.join(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
        let mut units: Vec<u16> = full.as_os_str().encode_wide().collect();
        if units.contains(&0) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        units.push(0);
        Ok(units)
    };
    let from = wide(from)?;
    let to = wide(to)?;
    // SAFETY: the synchronous call uses live, NUL-terminated path buffers. The
    // flags request persistence without a cross-volume copy fallback.
    if unsafe {
        MoveFileExW(
            from.as_ptr(),
            to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
