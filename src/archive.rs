//! Unpacking a downloaded archive inside the extension.
//!
//! Zed's `download_file` unpacks while it downloads, so a download that is
//! checked first ([`crate::integrity`]) is unpacked here. The formats are the
//! ones JetBrains ships the IntelliJ server in: zip and gzip-compressed tar.
//!
//! Every entry name must stay inside the destination, or nothing more is
//! unpacked. Links are not created: a symbolic or hard link to a file of the
//! archive becomes a copy of that file, and any other link is left out. The
//! files the archive marks executable are returned, because WASI cannot set
//! permissions; the caller applies them with Zed's `make_file_executable`.

use std::{
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
};

use flate2::read::MultiGzDecoder;
use tar::EntryType;
use zip::ZipArchive;

/// Large reads and writes keep the number of WASI calls low.
const BUFFER_SIZE: usize = 1 << 20;
const EXECUTABLE_BITS: u32 = 0o111;
/// A link target is a short relative path; the rest of a longer one is not read.
const MAX_LINK_TARGET_BYTES: u64 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveFormat {
    Zip,
    GzipTar,
}

/// Unpack the open `archive` into `destination` and return the unpacked
/// files the archive marks executable. It takes the open file, not a path,
/// so a caller that checked the file's hash unpacks the bytes it checked.
pub fn unpack(
    archive: File,
    destination: &Path,
    format: ArchiveFormat,
) -> Result<Vec<PathBuf>, String> {
    let reader = BufReader::with_capacity(BUFFER_SIZE, archive);
    let mut unpacked = Unpacked::new(destination);
    match format {
        ArchiveFormat::Zip => unpack_zip(reader, &mut unpacked),
        ArchiveFormat::GzipTar => unpack_tar_gz(reader, &mut unpacked),
    }?;
    unpacked.copy_links()?;
    Ok(unpacked.executables)
}

fn unpack_zip(reader: BufReader<File>, unpacked: &mut Unpacked) -> Result<(), String> {
    let mut zip = ZipArchive::new(reader).map_err(|err| err.to_string())?;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).map_err(|err| err.to_string())?;
        let name = entry.name().to_string();
        let mode = entry.unix_mode().unwrap_or(0);
        let kind = if entry.is_dir() {
            EntryKind::Directory
        } else if entry.is_symlink() {
            let mut target = String::new();
            (&mut entry)
                .take(MAX_LINK_TARGET_BYTES)
                .read_to_string(&mut target)
                .map_err(|err| format!("{name}: {err}"))?;
            EntryKind::Symlink(target)
        } else {
            EntryKind::File
        };
        unpacked.add(&name, kind, mode, &mut entry)?;
    }
    Ok(())
}

fn unpack_tar_gz(reader: BufReader<File>, unpacked: &mut Unpacked) -> Result<(), String> {
    let mut tar = tar::Archive::new(MultiGzDecoder::new(reader));
    for entry in tar.entries().map_err(|err| err.to_string())? {
        let mut entry = entry.map_err(|err| err.to_string())?;
        let name = utf8(entry.path_bytes().into_owned())?;
        let header = entry.header();
        let mode = header.mode().unwrap_or(0);
        let kind = match header.entry_type() {
            EntryType::Directory => EntryKind::Directory,
            EntryType::Regular | EntryType::Continuous => EntryKind::File,
            EntryType::Symlink => EntryKind::Symlink(link_target(&entry)?),
            EntryType::Link => EntryKind::HardLink(link_target(&entry)?),
            _ => EntryKind::Other,
        };
        unpacked.add(&name, kind, mode, &mut entry)?;
    }
    Ok(())
}

fn link_target(entry: &tar::Entry<impl Read>) -> Result<String, String> {
    utf8(entry.link_name_bytes().unwrap_or_default().into_owned())
}

fn utf8(bytes: Vec<u8>) -> Result<String, String> {
    String::from_utf8(bytes).map_err(|_| "An entry name is not valid UTF-8".to_string())
}

enum EntryKind {
    Directory,
    File,
    /// The target is relative to the directory of the link.
    Symlink(String),
    /// The target is relative to the root of the archive.
    HardLink(String),
    /// Devices, pipes and other entries that are not files.
    Other,
}

/// A link of the archive. Both paths are relative to the destination.
struct Link {
    path: PathBuf,
    /// `None` when the target is absolute or outside the destination.
    source: Option<PathBuf>,
}

struct Unpacked {
    destination: PathBuf,
    executables: Vec<PathBuf>,
    links: Vec<Link>,
}

impl Unpacked {
    fn new(destination: &Path) -> Self {
        Self {
            destination: destination.to_path_buf(),
            executables: Vec::new(),
            links: Vec::new(),
        }
    }

    fn add(
        &mut self,
        name: &str,
        kind: EntryKind,
        mode: u32,
        content: &mut dyn Read,
    ) -> Result<(), String> {
        let Some(path) = entry_path(name)? else {
            return Ok(());
        };
        match kind {
            EntryKind::Directory => create_dir(&self.destination.join(path)),
            EntryKind::File => self.write_file(&path, mode, content),
            EntryKind::Symlink(target) => {
                let source = link_source(&path, &target);
                self.links.push(Link { path, source });
                Ok(())
            }
            EntryKind::HardLink(target) => {
                let source = entry_path(&target)?;
                self.links.push(Link { path, source });
                Ok(())
            }
            EntryKind::Other => Ok(()),
        }
    }

    fn write_file(&mut self, path: &Path, mode: u32, content: &mut dyn Read) -> Result<(), String> {
        let target = self.destination.join(path);
        if let Some(parent) = target.parent() {
            create_dir(parent)?;
        }
        write_new_file(&target, content)
            .map_err(|err| format!("Failed to write {}: {err}", target.display()))?;
        if mode & EXECUTABLE_BITS != 0 {
            self.executables.push(target);
        }
        Ok(())
    }

    /// Replace each link with a copy of the file it points to, once all
    /// files are in place. A link can point to another link, so the links
    /// are tried again until a pass copies nothing.
    fn copy_links(&mut self) -> Result<(), String> {
        let mut pending = std::mem::take(&mut self.links);
        loop {
            let tried = pending.len();
            let mut waiting = Vec::new();
            for link in pending {
                if !self.copy_link(&link)? {
                    waiting.push(link);
                }
            }
            pending = waiting;
            if pending.is_empty() || pending.len() == tried {
                break;
            }
        }
        for link in pending {
            println!("Left out link {}", link.path.display());
        }
        Ok(())
    }

    /// Copy the file `link` points to, if it is there by now. A path that
    /// exists is kept: a link never replaces a file, also not the file it
    /// points to on a file system that ignores case.
    fn copy_link(&mut self, link: &Link) -> Result<bool, String> {
        let copy = self.destination.join(&link.path);
        if copy.exists() {
            return Ok(true);
        }
        let source = link.source.as_ref().map(|path| self.destination.join(path));
        let Some(source) = source.filter(|source| source.is_file()) else {
            return Ok(false);
        };
        if let Some(parent) = copy.parent() {
            create_dir(parent)?;
        }
        fs::copy(&source, &copy).map_err(|err| {
            format!(
                "Failed to copy {} to {}: {err}",
                source.display(),
                copy.display()
            )
        })?;
        if self.executables.contains(&source) {
            self.executables.push(copy);
        }
        Ok(true)
    }
}

fn write_new_file(path: &Path, content: &mut dyn Read) -> io::Result<()> {
    let mut file = BufWriter::with_capacity(BUFFER_SIZE, File::create(path)?);
    io::copy(content, &mut file)?;
    file.flush()
}

fn create_dir(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|err| format!("Failed to create {}: {err}", path.display()))
}

/// The relative path an entry name unpacks to, or `None` for the archive
/// root itself. Names that are absolute, climb with `..` or use Windows
/// separators or drive letters are refused.
fn entry_path(name: &str) -> Result<Option<PathBuf>, String> {
    let refused = || format!("The archive contains an unsafe path: {name}");
    if name.starts_with('/') {
        return Err(refused());
    }
    let mut path = PathBuf::new();
    for segment in name.split('/') {
        match segment {
            "" | "." => continue,
            ".." => return Err(refused()),
            _ if segment.contains(['\\', ':']) => return Err(refused()),
            _ => path.push(segment),
        }
    }
    Ok((!path.as_os_str().is_empty()).then_some(path))
}

/// The file a link at `link` points to, relative to the destination, or
/// `None` when the target is absolute or outside the destination.
fn link_source(link: &Path, target: &str) -> Option<PathBuf> {
    if target.starts_with('/') || target.contains(['\\', ':']) {
        return None;
    }
    let mut segments: Vec<String> = link
        .parent()?
        .iter()
        .map(|segment| segment.to_string_lossy().into_owned())
        .collect();
    for segment in target.split('/') {
        match segment {
            "" | "." => continue,
            ".." => {
                segments.pop()?;
            }
            _ => segments.push(segment.to_string()),
        }
    }
    Some(segments.iter().collect())
}

#[cfg(test)]
mod tests {
    use flate2::{Compression, write::GzEncoder};
    use zip::{ZipWriter, write::SimpleFileOptions};

    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = crate::util::test_util::unique_temp_dir(&format!("archive-{label}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn unpack_path(
        archive: &Path,
        destination: &Path,
        format: ArchiveFormat,
    ) -> Result<Vec<PathBuf>, String> {
        let file = File::open(archive).map_err(|err| err.to_string())?;
        unpack(file, destination, format)
    }

    fn write_zip(path: &Path, build: impl FnOnce(&mut ZipWriter<File>)) {
        let mut zip = ZipWriter::new(File::create(path).unwrap());
        build(&mut zip);
        zip.finish().unwrap();
    }

    fn zip_file(zip: &mut ZipWriter<File>, name: &str, mode: u32, content: &[u8]) {
        let options = SimpleFileOptions::default().unix_permissions(mode);
        zip.start_file(name, options).unwrap();
        zip.write_all(content).unwrap();
    }

    fn tar_header(name: &str, kind: EntryType, mode: u32, size: u64) -> tar::Header {
        let mut header = tar::Header::new_gnu();
        // Written directly: `set_path` refuses the unsafe names tested here.
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        header.set_entry_type(kind);
        header.set_mode(mode);
        header.set_size(size);
        header
    }

    fn write_tar_gz(path: &Path, build: impl FnOnce(&mut tar::Builder<GzEncoder<File>>)) {
        let encoder = GzEncoder::new(File::create(path).unwrap(), Compression::fast());
        let mut tar = tar::Builder::new(encoder);
        build(&mut tar);
        tar.into_inner().unwrap().finish().unwrap();
    }

    fn tar_file(tar: &mut tar::Builder<GzEncoder<File>>, name: &str, mode: u32, content: &[u8]) {
        let mut header = tar_header(name, EntryType::Regular, mode, content.len() as u64);
        header.set_cksum();
        tar.append(&header, content).unwrap();
    }

    fn tar_link(tar: &mut tar::Builder<GzEncoder<File>>, name: &str, target: &str) {
        tar_link_entry(tar, EntryType::Symlink, name, target);
    }

    fn tar_hard_link(tar: &mut tar::Builder<GzEncoder<File>>, name: &str, target: &str) {
        tar_link_entry(tar, EntryType::Link, name, target);
    }

    fn tar_link_entry(
        tar: &mut tar::Builder<GzEncoder<File>>,
        kind: EntryType,
        name: &str,
        target: &str,
    ) {
        let mut header = tar_header(name, kind, 0o777, 0);
        header.set_link_name(target).unwrap();
        header.set_cksum();
        tar.append(&header, io::empty()).unwrap();
    }

    #[test]
    fn zip_files_links_and_executable_bits() {
        let dir = temp_dir("zip");
        let archive = dir.join("server.zip");
        write_zip(&archive, |zip| {
            zip_file(zip, "server/bin/intellij-server", 0o755, b"launcher");
            zip_file(zip, "server/legal/base/LICENSE", 0o644, b"license");
            zip.add_symlink(
                "server/legal/other/LICENSE",
                "../base/LICENSE",
                SimpleFileOptions::default(),
            )
            .unwrap();
            zip.add_symlink(
                "server/escape",
                "../../outside",
                SimpleFileOptions::default(),
            )
            .unwrap();
            zip.add_directory("server/empty/", SimpleFileOptions::default())
                .unwrap();
        });
        let out = dir.join("out");

        let executables = unpack_path(&archive, &out, ArchiveFormat::Zip).unwrap();

        assert_eq!(executables, [out.join("server/bin/intellij-server")]);
        assert_eq!(
            fs::read(out.join("server/bin/intellij-server")).unwrap(),
            b"launcher"
        );
        assert_eq!(
            fs::read(out.join("server/legal/other/LICENSE")).unwrap(),
            b"license"
        );
        assert!(!out.join("server/escape").exists());
        assert!(out.join("server/empty").is_dir());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tar_gz_files_links_and_executable_bits() {
        let dir = temp_dir("tar");
        let archive = dir.join("server.tar.gz");
        write_tar_gz(&archive, |tar| {
            tar_file(tar, "server/bin/intellij-server", 0o755, b"launcher");
            tar_file(tar, "server/jbr/legal/base/LICENSE", 0o644, b"license");
            tar_link(tar, "server/jbr/legal/other/LICENSE", "../base/LICENSE");
            tar_link(tar, "server/jbr/absolute", "/etc/passwd");
        });
        let out = dir.join("out");

        let executables = unpack_path(&archive, &out, ArchiveFormat::GzipTar).unwrap();

        assert_eq!(executables, [out.join("server/bin/intellij-server")]);
        assert_eq!(
            fs::read(out.join("server/jbr/legal/other/LICENSE")).unwrap(),
            b"license"
        );
        assert!(!out.join("server/jbr/absolute").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn zip_entries_cannot_leave_the_destination() {
        let dir = temp_dir("zip-unsafe");
        let archive = dir.join("evil.zip");
        write_zip(&archive, |zip| {
            zip_file(zip, "server/../../evil", 0o644, b"x")
        });

        let err = unpack_path(&archive, &dir.join("out"), ArchiveFormat::Zip).unwrap_err();

        assert!(err.contains("unsafe path"), "{err}");
        assert!(!dir.join("evil").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tar_entries_cannot_leave_the_destination() {
        let dir = temp_dir("tar-unsafe");
        let archive = dir.join("evil.tar.gz");
        write_tar_gz(&archive, |tar| tar_file(tar, "../evil", 0o644, b"x"));

        let err = unpack_path(&archive, &dir.join("out"), ArchiveFormat::GzipTar).unwrap_err();

        assert!(err.contains("unsafe path"), "{err}");
        assert!(!dir.join("evil").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn zip_names_with_backslashes_are_refused() {
        let dir = temp_dir("zip-backslash");
        let archive = dir.join("evil.zip");
        write_zip(&archive, |zip| {
            zip_file(zip, r"server\..\..\evil", 0o644, b"x")
        });

        let err = unpack_path(&archive, &dir.join("out"), ArchiveFormat::Zip).unwrap_err();

        assert!(err.contains("unsafe path"), "{err}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn links_never_replace_files_and_broken_links_are_left_out() {
        let dir = temp_dir("tar-links");
        let archive = dir.join("server.tar.gz");
        write_tar_gz(&archive, |tar| {
            tar_file(tar, "server/legal/LICENSE", 0o644, b"license");
            tar_file(tar, "server/legal/NOTICE", 0o644, b"notice");
            tar_link(tar, "server/legal/LICENSE", "LICENSE");
            tar_link(tar, "server/legal/NOTICE", "LICENSE");
            tar_link(tar, "server/loop", "loop");
            tar_link(tar, "server/notices", "legal");
        });
        let out = dir.join("out");

        unpack_path(&archive, &out, ArchiveFormat::GzipTar).unwrap();

        assert_eq!(
            fs::read(out.join("server/legal/LICENSE")).unwrap(),
            b"license"
        );
        assert_eq!(
            fs::read(out.join("server/legal/NOTICE")).unwrap(),
            b"notice"
        );
        assert!(!out.join("server/loop").exists());
        assert!(!out.join("server/notices").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn link_chains_and_hard_links_become_executable_copies() {
        let dir = temp_dir("tar-chains");
        let archive = dir.join("server.tar.gz");
        write_tar_gz(&archive, |tar| {
            // The first link points to a link that is copied after it.
            tar_link(tar, "server/lib/libz.so", "libz.so.1");
            tar_link(tar, "server/lib/libz.so.1", "libz.so.1.2");
            tar_file(tar, "server/lib/libz.so.1.2", 0o755, b"library");
            tar_hard_link(tar, "server/bin/libz", "server/lib/libz.so.1.2");
        });
        let out = dir.join("out");
        let copies = [
            "server/bin/libz",
            "server/lib/libz.so",
            "server/lib/libz.so.1",
            "server/lib/libz.so.1.2",
        ]
        .map(|name| out.join(name));

        let mut executables = unpack_path(&archive, &out, ArchiveFormat::GzipTar).unwrap();

        executables.sort();
        assert_eq!(executables, copies);
        for copy in copies {
            assert_eq!(fs::read(copy).unwrap(), b"library");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hard_links_cannot_point_outside_the_destination() {
        let dir = temp_dir("tar-hard-link");
        let archive = dir.join("server.tar.gz");
        write_tar_gz(&archive, |tar| {
            tar_hard_link(tar, "server/passwd", "../outside");
        });

        let err = unpack_path(&archive, &dir.join("out"), ArchiveFormat::GzipTar).unwrap_err();

        assert!(err.contains("unsafe path"), "{err}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_cannot_replace_a_directory() {
        let dir = temp_dir("tar-conflict");
        let archive = dir.join("server.tar.gz");
        write_tar_gz(&archive, |tar| {
            tar_file(tar, "server/bin/launcher", 0o755, b"launcher");
            tar_file(tar, "server/bin", 0o644, b"x");
        });

        assert!(unpack_path(&archive, &dir.join("out"), ArchiveFormat::GzipTar).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn entry_paths_stay_relative() {
        assert_eq!(entry_path("a/./b/c").unwrap(), Some(PathBuf::from("a/b/c")));
        assert_eq!(entry_path("a/b/").unwrap(), Some(PathBuf::from("a/b")));
        assert_eq!(entry_path("./").unwrap(), None);
        for name in ["/etc/passwd", "a/../../b", "..", r"a\..\b", "C:/x", "a/c:d"] {
            assert!(entry_path(name).is_err(), "{name}");
        }
    }

    #[test]
    fn link_sources_stay_inside_the_destination() {
        let link = Path::new("jbr/legal/java.se/LICENSE");
        assert_eq!(
            link_source(link, "../java.base/LICENSE"),
            Some(PathBuf::from("jbr/legal/java.base/LICENSE"))
        );
        assert_eq!(link_source(link, "../../../../x"), None);
        assert_eq!(link_source(link, "/etc/passwd"), None);
        assert_eq!(link_source(Path::new("LICENSE"), "../x"), None);
    }

    #[test]
    fn missing_or_broken_archives_fail() {
        let dir = temp_dir("broken");
        let archive = dir.join("broken.zip");
        assert!(unpack_path(&archive, &dir.join("out"), ArchiveFormat::Zip).is_err());
        fs::write(&archive, b"not an archive").unwrap();
        assert!(unpack_path(&archive, &dir.join("out"), ArchiveFormat::Zip).is_err());
        assert!(unpack_path(&archive, &dir.join("out"), ArchiveFormat::GzipTar).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
