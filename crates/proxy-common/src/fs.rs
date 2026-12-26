//! Atomic file replacement, shared by the proxy's caches and the extension's
//! update-check records.

use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

/// How [`write_atomically`] finishes the file.
#[derive(Clone, Copy, Debug, Default)]
pub struct WriteOptions {
    /// Make the file read-only (e.g. a cached copy users must not edit).
    pub read_only: bool,
    /// `fsync` before the rename, so a crash never leaves a partial file.
    pub sync: bool,
}

/// Replace `target` with `content`: write a uniquely named sibling, then
/// rename it over `target`, so readers never see a partial file. Creates the
/// parent directory; the temporary file is removed on failure.
pub fn write_atomically(target: &Path, content: &[u8], options: WriteOptions) -> io::Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let (temporary, mut file) = create_temporary(target)?;
    let result = (|| {
        file.write_all(content)?;
        if options.sync {
            file.sync_all()?;
        }
        drop(file);
        if options.read_only {
            let mut permissions = fs::metadata(&temporary)?.permissions();
            permissions.set_readonly(true);
            fs::set_permissions(&temporary, permissions)?;
        }
        replace_file(&temporary, target)
    })();
    if result.is_err() {
        make_writable(&temporary);
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// A new sibling of `target` no other writer (thread, process) uses.
fn create_temporary(target: &Path) -> io::Result<(PathBuf, fs::File)> {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut attempts = 0;
    loop {
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let temporary = target.with_file_name(format!("{name}.tmp-{nonce}-{sequence}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(file) => return Ok((temporary, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && attempts < 16 => {
                attempts += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Move `temporary` over `target`. A Unix rename replaces the target
/// atomically, so readers never see it missing.
#[cfg(not(windows))]
fn replace_file(temporary: &Path, target: &Path) -> io::Result<()> {
    fs::rename(temporary, target)
}

/// Move `temporary` over `target`. Windows cannot rename over a read-only
/// file, so clear its read-only attribute and retry the same atomic rename.
#[cfg(windows)]
fn replace_file(temporary: &Path, target: &Path) -> io::Result<()> {
    match fs::rename(temporary, target) {
        Err(_)
            if target
                .metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().readonly()) =>
        {
            let original = target.metadata()?.permissions();
            let mut writable = original.clone();
            writable.set_readonly(false);
            fs::set_permissions(target, writable)?;
            if let Err(retry) = fs::rename(temporary, target) {
                let _ = fs::set_permissions(target, original);
                return Err(retry);
            }
            Ok(())
        }
        result => result,
    }
}

#[allow(clippy::permissions_set_readonly_false)]
/// Clear the read-only flag (e.g. to edit or delete a read-only copy).
pub fn make_writable(path: &Path) {
    if let Ok(metadata) = fs::metadata(path) {
        let mut permissions = metadata.permissions();
        permissions.set_readonly(false);
        let _ = fs::set_permissions(path, permissions);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_files_and_leaves_no_temporaries() {
        let dir = crate::test_util::unique_temp_dir("proxy-common-fs");
        let target = dir.join("sub/file.txt");
        write_atomically(&target, b"one", WriteOptions::default()).unwrap();
        let read_only = WriteOptions {
            read_only: true,
            sync: true,
        };
        write_atomically(&target, b"two", read_only).unwrap();
        write_atomically(&target, b"three", read_only).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"three");
        assert!(fs::metadata(&target).unwrap().permissions().readonly());
        assert_eq!(fs::read_dir(target.parent().unwrap()).unwrap().count(), 1);
        make_writable(&target);
        fs::remove_dir_all(&dir).unwrap();
    }
}
