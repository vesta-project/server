//! Linux inherited socket descriptors and kernel peer credentials.
#![allow(unsafe_code)]

use std::{
    env, fs, io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            fs::{FileTypeExt, MetadataExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::Path,
};

// Linux socket options from asm-generic/socket.h. These values hold on the
// supported x86_64 and aarch64 Linux targets.
const SOL_SOCKET: i32 = 1;
const SO_PEERCRED: i32 = 17;
const SO_ACCEPTCONN: i32 = 30;

unsafe extern "C" {
    fn getsockopt(
        fd: i32,
        level: i32,
        name: i32,
        value: *mut std::ffi::c_void,
        len: *mut u32,
    ) -> i32;
}

fn socket_option<const N: usize>(fd: &impl AsRawFd, option: i32) -> io::Result<[u8; N]> {
    let mut value = [0; N];
    let mut len = N as u32;
    // SAFETY: the borrowed descriptor stays open and the kernel can write at
    // most len bytes into the initialized buffer.
    if unsafe {
        getsockopt(
            fd.as_raw_fd(),
            SOL_SOCKET,
            option,
            value.as_mut_ptr().cast(),
            &mut len,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    if len as usize != N {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(value)
}

pub(super) fn from_systemd(path: &Path) -> Result<UnixListener, String> {
    let pid = env::var("LISTEN_PID")
        .ok()
        .and_then(|pid| pid.parse::<u32>().ok());
    if pid != Some(std::process::id()) || env::var("LISTEN_FDS").as_deref() != Ok("1") {
        return Err("updater_socket_activation_required".into());
    }
    let metadata = fs::metadata("/proc/self/fd/3").map_err(|_| "updater_socket_invalid_fd")?;
    if !metadata.file_type().is_socket() {
        return Err("updater_socket_invalid_fd".into());
    }
    // SAFETY: systemd delivers descriptor 3 to this single-threaded coordinator and
    // the metadata check above confirmed it is open. Take it exactly once.
    let inherited = unsafe { OwnedFd::from_raw_fd(3) };
    // A clone is close-on-exec so systemctl never retains a listening fd.
    let fd = inherited
        .try_clone()
        .map_err(|_| "updater_socket_clone_failed")?;
    drop(inherited);
    adopt(fd, path)
}

fn adopt(fd: OwnedFd, path: &Path) -> Result<UnixListener, String> {
    if socket_option::<4>(&fd, SO_ACCEPTCONN)
        .map(i32::from_ne_bytes)
        .ok()
        != Some(1)
    {
        return Err("updater_socket_not_listening".into());
    }
    let listener = UnixListener::from(fd);
    let local = listener
        .local_addr()
        .map_err(|_| "updater_socket_invalid_address")?;
    if local.as_pathname() != Some(path) {
        return Err("updater_socket_wrong_address".into());
    }
    Ok(listener)
}

pub(super) fn require_root_peer(stream: &UnixStream) -> Result<(), String> {
    let credentials =
        socket_option::<12>(stream, SO_PEERCRED).map_err(|_| "updater_socket_peer_unavailable")?;
    let uid = u32::from_ne_bytes(credentials[4..8].try_into().unwrap());
    if uid != 0 {
        return Err("updater_socket_requires_root_operator".into());
    }
    Ok(())
}

pub(super) fn validate_trust_directory(path: &Path) -> Result<(), String> {
    validate_state_path(path, false)?;
    let metadata = fs::symlink_metadata(path.join("updater-state.json"))
        .map_err(|_| "updater_trust_missing")?;
    if !metadata.is_file() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
        return Err("updater_trust_file_unsafe".into());
    }
    Ok(())
}

pub(super) fn validate_state_path(path: &Path, allow_missing: bool) -> Result<(), String> {
    if !path.is_absolute()
        || path
            .components()
            .any(|part| part == std::path::Component::ParentDir)
    {
        return Err("updater_trust_path_invalid".into());
    }
    for dir in path.ancestors() {
        let metadata = match fs::symlink_metadata(dir) {
            Ok(metadata) => metadata,
            Err(error)
                if dir == path && allow_missing && error.kind() == io::ErrorKind::NotFound =>
            {
                continue;
            }
            Err(_) => return Err("updater_trust_directory_missing".into()),
        };
        if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            return Err("updater_trust_directory_unsafe".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn adoption_receives_the_connection_already_queued_on_the_listener() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("updater.sock");
        let original = UnixListener::bind(&path).unwrap();
        let mut client = UnixStream::connect(&path).unwrap();
        client.write_all(b"queued").unwrap();
        let adopted = adopt(original.into(), &path).unwrap();
        let (mut accepted, _) = adopted.accept().unwrap();
        let mut bytes = [0; 6];
        accepted.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"queued");
        drop(adopted);
        assert!(path.exists());
    }
}
