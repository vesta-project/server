//! Admission for the pinned Linux adapter's host-side inputs.
#![allow(unsafe_code)]

use super::{RuntimeError, overlaps};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs, io,
    os::unix::{ffi::OsStringExt, fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::Command,
};

const HELPER: &str = "vesta-sandbox-exec";
const EXPECTED_HELPER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/sandbox-helper"));
const UNAVAILABLE: RuntimeError = RuntimeError::IsolationUnavailable;

pub(super) struct Tools {
    pub bwrap: PathBuf,
    helper: PathBuf,
}

impl Tools {
    pub fn resolve(visible: &[PathBuf], protected: &[PathBuf]) -> Result<Self, RuntimeError> {
        // Resolve adjacent to the actual running component (including a versioned
        // release slot). Build and development overrides grant no trust.
        let exe = std::env::current_exe().map_err(|_| UNAVAILABLE)?;
        let bin = exe.parent().ok_or(UNAVAILABLE)?;
        let helper = exe.with_file_name(HELPER);
        let bwrap = PathBuf::from("/usr/bin/bwrap");
        if EXPECTED_HELPER.is_empty() {
            return Err(UNAVAILABLE);
        }
        for file in [&bwrap, &helper, &exe] {
            trusted_ancestors(file.parent().ok_or(UNAVAILABLE)?, 0).map_err(|_| UNAVAILABLE)?;
            let meta = fs::symlink_metadata(file).map_err(|_| UNAVAILABLE)?;
            if !meta.is_file() || !owned(&meta, 0) || meta.mode() & 0o111 == 0 {
                return Err(UNAVAILABLE);
            }
        }
        let helper_meta = fs::metadata(&helper).map_err(|_| UNAVAILABLE)?;
        if helper_meta.mode() & 0o6000 != 0
            || helper_meta.len() != EXPECTED_HELPER.len() as u64
            || fs::read(&helper).map_err(|_| UNAVAILABLE)? != EXPECTED_HELPER
            || visible.iter().any(|root| overlaps(root, bin))
            || protected.iter().any(|path| overlaps(path, &helper))
            || vesta_sandbox::bubblewrap_path().as_deref() != Some(bwrap.as_path())
            || vesta_sandbox::landlock_helper_path().as_deref() != Some(helper.as_path())
        {
            return Err(UNAVAILABLE);
        }
        Ok(Self { bwrap, helper })
    }

    pub fn validate_spawn(&self, wrapper: &Path, args: &[String]) -> Result<(), RuntimeError> {
        // The pinned adapter repeats lookup during preparation. Check the returned
        // executable and the helper it will actually invoke before running either.
        let helper = self.helper.to_str().ok_or(UNAVAILABLE)?;
        let separator = args.iter().position(|arg| arg == "--").ok_or(UNAVAILABLE)?;
        if wrapper != self.bwrap
            || args.get(separator + 1).map(String::as_str) != Some(helper)
            || !args[..separator]
                .windows(3)
                .any(|mount| mount == ["--ro-bind", helper, helper])
        {
            return Err(UNAVAILABLE);
        }
        Ok(())
    }
}

pub(super) fn validate_roots(
    game: &Path,
    runtimes: &[PathBuf],
    system: &[PathBuf],
) -> Result<(), RuntimeError> {
    // SAFETY: geteuid has no preconditions and changes no state.
    let uid = unsafe { libc::geteuid() };
    if uid == 0
        || game.canonicalize().ok().as_deref() != Some(game)
        || system.iter().any(|path| overlaps(game, path))
    {
        return Err(UNAVAILABLE);
    }
    trusted_ancestors(game, uid).map_err(|_| UNAVAILABLE)?;
    for runtime in runtimes {
        if runtime.canonicalize().ok().as_deref() != Some(runtime.as_path()) {
            return Err(UNAVAILABLE);
        }
        trusted_ancestors(runtime, 0).map_err(|_| UNAVAILABLE)?;
    }
    let application_paths = || std::iter::once(game).chain(runtimes.iter().map(PathBuf::as_path));
    if application_paths().any(|path| {
        ["/dev", "/proc", "/sys"]
            .iter()
            .any(|reserved| overlaps(path, Path::new(reserved)))
    }) {
        return Err(UNAVAILABLE);
    }
    for path in system {
        let meta = fs::symlink_metadata(path).map_err(|_| UNAVAILABLE)?;
        if !(meta.is_dir() || meta.is_file()) || !owned(&meta, 0) {
            return Err(UNAVAILABLE);
        }
        trusted_ancestors(path.parent().ok_or(UNAVAILABLE)?, 0).map_err(|_| UNAVAILABLE)?;
    }
    // Directory binds are recursive. Reject nested mounts and binds of host
    // subtrees that lexically disjoint paths could otherwise bring into view.
    let mounts = fs::read_to_string("/proc/self/mountinfo").map_err(|_| UNAVAILABLE)?;
    validate_mounts(&mounts, game, runtimes, system)?;
    validate_tree(game, None).map_err(|_| UNAVAILABLE)?;
    for runtime in runtimes {
        validate_tree(runtime, Some(0)).map_err(|_| UNAVAILABLE)?;
    }
    Ok(())
}

fn validate_mounts(
    mountinfo: &str,
    game: &Path,
    runtimes: &[PathBuf],
    system: &[PathBuf],
) -> Result<(), RuntimeError> {
    struct Mount<'a> {
        parent: &'a str,
        device: &'a str,
        root: PathBuf,
        target: PathBuf,
    }

    let mut filesystems = HashSet::new();
    let mut repeated_roots = HashSet::new();
    let mut mounts = HashMap::new();
    for line in mountinfo.lines() {
        let mut fields = line.split_ascii_whitespace();
        let id = fields.next().ok_or(UNAVAILABLE)?;
        let parent = fields.next().ok_or(UNAVAILABLE)?;
        let device = fields.next().ok_or(UNAVAILABLE)?;
        let root = mount_path(fields.next().ok_or(UNAVAILABLE)?).ok_or(UNAVAILABLE)?;
        let target = mount_path(fields.next().ok_or(UNAVAILABLE)?).ok_or(UNAVAILABLE)?;
        if root == Path::new("/") && !filesystems.insert(device) {
            repeated_roots.insert(device);
        }
        mounts.insert(
            id,
            Mount {
                parent,
                device,
                root,
                target,
            },
        );
    }
    for mount in mounts.values() {
        let target = &mount.target;
        let alias = mount.root != Path::new("/") || repeated_roots.contains(mount.device);
        // ReadWritePaths can bind a service's data ancestor to itself. Its source
        // must be exactly the path that was visible through the parent mount.
        let game_ancestor_alias = alias
            && game.starts_with(target)
            && !mounts.get(mount.parent).is_some_and(|parent| {
                mount.device == parent.device
                    && target.strip_prefix(&parent.target).is_ok_and(|suffix| {
                        !suffix.as_os_str().is_empty() && mount.root == parent.root.join(suffix)
                    })
            });
        if target.starts_with(game)
            || game_ancestor_alias
            || runtimes
                .iter()
                .any(|path| target.starts_with(path) || (alias && path.starts_with(target)))
            || system.iter().any(|path| {
                (target != path && target.starts_with(path)) || (alias && path.starts_with(target))
            })
        {
            return Err(UNAVAILABLE);
        }
    }
    Ok(())
}

pub(super) fn validate_temp(
    cleanup: &[PathBuf],
    visible: &[PathBuf],
    protected: &[PathBuf],
) -> Result<(), RuntimeError> {
    let [temp] = cleanup else {
        return Err(UNAVAILABLE);
    };
    // SAFETY: geteuid has no preconditions and changes no state.
    let uid = unsafe { libc::geteuid() };
    trusted_ancestors(temp, uid).map_err(|_| UNAVAILABLE)?;
    let meta = fs::symlink_metadata(temp).map_err(|_| UNAVAILABLE)?;
    if !owned(&meta, uid)
        || meta.mode() & 0o077 != 0
        || visible
            .iter()
            .chain(protected)
            .any(|path| overlaps(temp, path))
    {
        return Err(UNAVAILABLE);
    }
    Ok(())
}

fn mount_path(field: &str) -> Option<PathBuf> {
    let mut result = Vec::with_capacity(field.len());
    let mut bytes = field.as_bytes();
    while let Some((&first, remaining)) = bytes.split_first() {
        if first == b'\\' {
            let escape = remaining.get(..3)?;
            let value = match escape {
                b"040" => b' ',
                b"011" => b'\t',
                b"012" => b'\n',
                b"134" => b'\\',
                _ => return None,
            };
            result.push(value);
            bytes = &remaining[3..];
        } else {
            result.push(first);
            bytes = remaining;
        }
    }
    Some(OsString::from_vec(result).into())
}

fn owned(meta: &fs::Metadata, uid: u32) -> bool {
    meta.uid() == uid && meta.mode() & 0o022 == 0
}

fn trusted_ancestors(path: &Path, uid: u32) -> io::Result<()> {
    for directory in path.ancestors() {
        let meta = fs::symlink_metadata(directory)?;
        // A root-owned sticky parent such as /tmp cannot rename a service-owned
        // fixture directory on behalf of an unrelated account.
        let sticky = uid != 0 && directory != path && meta.uid() == 0 && meta.mode() & 0o1000 != 0;
        if !meta.is_dir() || !(owned(&meta, 0) || owned(&meta, uid) || sticky) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}

fn validate_tree(root: &Path, owner: Option<u32>) -> io::Result<()> {
    let mut directories = vec![fs::read_dir(root)?];
    while let Some(directory) = directories.last_mut() {
        let Some(entry) = directory.next() else {
            directories.pop();
            continue;
        };
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_symlink() && owner.is_some_and(|uid| meta.uid() == uid) {
            // Runtime links resolve in the restricted mount view. Never follow
            // them here or admit a symlink as a mount root.
            continue;
        }
        if owner.is_some_and(|uid| !owned(&meta, uid)) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if meta.is_dir() {
            directories.push(fs::read_dir(entry.path())?);
        } else if !meta.is_file() || meta.nlink() != 1 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}

pub(super) fn close_ambient_descriptors(command: &mut Command) {
    // SAFETY: close_range is a direct child-side syscall. CLOEXEC leaves Rust's
    // spawn error pipe usable up to exec and preserves descriptors 0 through 2.
    unsafe {
        command.pre_exec(|| {
            if libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) == 0
            {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn systemd_same_path_binds_are_allowed_only_above_the_game() {
        let mountinfo = "543 220 8:32 / / ro - ext4 /dev/sdc rw\n\
            655 543 8:32 /home /home rw - ext4 /dev/sdc rw\n\
            656 655 8:32 /home/service/data /home/service/data rw - ext4 /dev/sdc rw\n";
        let game = Path::new("/home/service/data/servers/fixture/game");
        assert!(validate_mounts(mountinfo, game, &[], &[]).is_ok());

        let wrong_source = mountinfo.replace(
            "/home/service/data /home/service/data",
            "/home/other/data /home/service/data",
        );
        assert!(validate_mounts(&wrong_source, game, &[], &[]).is_err());
        let wrong_device = mountinfo.replace("656 655 8:32", "656 655 8:33");
        assert!(validate_mounts(&wrong_device, game, &[], &[]).is_err());

        for path in [game.to_path_buf(), game.join("world")] {
            let nested = format!(
                "{mountinfo}657 656 8:32 {0} {0} rw - ext4 /dev/sdc rw\n",
                path.display()
            );
            assert!(validate_mounts(&nested, game, &[], &[]).is_err());
        }
        let runtime = PathBuf::from("/home/service/data/jdk");
        assert!(validate_mounts(mountinfo, game, std::slice::from_ref(&runtime), &[]).is_err());
        assert!(validate_mounts(mountinfo, game, &[], &[runtime]).is_err());
    }
}
