//! Per-user directories under the system temp dir.
//!
//! The navigation caches (IntelliJ library sources, JDTLS decompiled classes)
//! live in temp so the OS cleans them up (macOS deletes unused `$TMPDIR`
//! items after ~3 days, Linux clears `/tmp` at boot or via systemd-tmpfiles,
//! Windows Storage Sense cleans `%TEMP%`). macOS and Windows temp dirs are
//! already per user; Linux `/tmp` is shared, so on Unix the directory name
//! carries the uid (`<name>-<uid>`), is created `0700`, and is refused if it
//! is a symlink or owned by someone else — another user must neither break
//! navigation (by owning the directory) nor plant files in it.

pub use imp::user_temp_dir;

#[cfg(unix)]
mod imp {
    use std::{
        env, fs,
        io::ErrorKind,
        os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
        path::{Path, PathBuf},
    };

    use crate::lsp_error;

    /// Return `<temp>/<name>-<uid>`, creating it if needed. `None` if it
    /// exists but is not a private directory owned by the current user.
    pub fn user_temp_dir(name: &str) -> Option<PathBuf> {
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        let dir = env::temp_dir().join(format!("{name}-{uid}"));
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => Some(dir),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                verify_private(&dir, uid).then_some(dir)
            }
            Err(error) => {
                lsp_error!("Cannot create {}: {error}", dir.display());
                None
            }
        }
    }

    /// The existing entry must be a real directory (not a symlink) owned by
    /// `uid`; group/other permissions are stripped if present.
    fn verify_private(dir: &Path, uid: u32) -> bool {
        let Ok(metadata) = fs::symlink_metadata(dir) else {
            return false;
        };
        if !metadata.is_dir() || metadata.uid() != uid {
            lsp_error!(
                "Refusing {}: not a directory owned by the current user",
                dir.display()
            );
            return false;
        }
        if metadata.mode() & 0o077 != 0 {
            return fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).is_ok();
        }
        true
    }
}

#[cfg(not(unix))]
mod imp {
    use std::{env, fs, path::PathBuf};

    /// Windows `%TEMP%` is per user.
    pub fn user_temp_dir(name: &str) -> Option<PathBuf> {
        let dir = env::temp_dir().join(name);
        fs::create_dir_all(&dir).ok()?;
        Some(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_a_reusable_private_directory() {
        let name = format!("user-temp-test-{}", std::process::id());
        let first = user_temp_dir(&name).unwrap();
        assert!(first.is_dir());
        assert_eq!(user_temp_dir(&name).unwrap(), first);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&first).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        std::fs::remove_dir(first).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinks() {
        let name = format!("user-temp-link-{}", std::process::id());
        let target = std::env::temp_dir().join(format!("{name}-target"));
        std::fs::create_dir_all(&target).unwrap();
        let dir = user_temp_dir(&name).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        std::os::unix::fs::symlink(&target, &dir).unwrap();
        assert_eq!(user_temp_dir(&name), None);
        std::fs::remove_file(&dir).unwrap();
        std::fs::remove_dir(&target).unwrap();
    }
}
