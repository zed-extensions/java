//! Library-source materialization for the IntelliJ server (`intellij` mode).
//!
//! intellij-server reports locations inside libraries and the JDK as
//! `jar:///<archive>!/<entry>` URIs (e.g. `…/lib/src.zip!/java.base/java/lang/System.java`).
//! Zed cannot open those: it turns them into a nonexistent `file://…!/…` path
//! and shows an empty buffer. Unlike JDTLS's `jdt://` URIs, the source is a
//! plain archive entry on disk, so the proxy extracts it into a cache and
//! rewrites the URI to the cached `file://` path.
//!
//! - The cache is a per-user directory in the system temp dir (see
//!   `user_temp`), so the OS cleans it up. It keeps the entry's relative path
//!   (so Zed shows `java/lang/System.java`) and stores the original `jar:`
//!   prefix per archive so URIs can be mapped back — also from a different
//!   proxy process.
//! - Extracted files are read-only and verified (size + CRC-32) against the
//!   archive before reuse, so an edited or stale copy is never served. A
//!   verified copy is checked again whenever it or its archive changes on disk.
//! - Opened archives, extracted URIs and failed lookups are cached in memory:
//!   parsing the central directory of the JDK's `src.zip` (~15k entries) costs
//!   ~30 ms, which must not be paid per URI on the proxy's single output
//!   thread. Lookups that fail because of an archive's contents are not retried
//!   until the archive changes; I/O failures are retried after a short delay.
//! - Only URI-valued fields are rewritten — never edit text, completion
//!   inserts or document contents.

use percent_encoding::percent_decode_str;
use proxy_common::{
    contract::{sha1_hex, ENTRY_CACHE, LIBRARY_SOURCES_DIR},
    file_uri_to_path,
    fs::{write_atomically, WriteOptions},
    path_to_file_uri, ZED_PATH_ENCODE_SET,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, BufReader, Read},
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant, UNIX_EPOCH},
};

use java_proxy::{
    json_walk::{rewrite_fields, URI_KEYS},
    lsp_info, lsp_warn, user_temp,
};

/// File in each per-archive directory holding the server's `jar:…!/` prefix.
const PREFIX_FILE: &str = ".jar-prefix";
/// Entries larger than this are not extracted (sources are small; guards
/// against pathological archives, including entries lying about their size).
const MAX_ENTRY_BYTES: u64 = 32 * 1024 * 1024;
/// Open archives kept in memory (least recently used is closed first).
const MAX_OPEN_ARCHIVES: usize = 16;
/// Remembered unresolvable URIs (each is logged once).
const MAX_MISSES: usize = 4096;
/// Remembered extracted URIs and verified copies.
const MAX_EXTRACTED: usize = 16 * 1024;
/// How long an I/O failure is remembered before the URI is tried again.
const RETRY_AFTER: Duration = Duration::from_secs(2);

static CACHE_ROOT: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Set up the cache root, a per-user directory under the system temp dir
/// (see [`user_temp`]) so the OS cleans it up. Without one (e.g. another
/// user owns the directory name), library URIs are left unrewritten.
pub fn init_cache_root() {
    CACHE_ROOT.get_or_init(|| {
        let root = user_temp::user_temp_dir(LIBRARY_SOURCES_DIR);
        if root.is_none() {
            lsp_warn!("[library] no private cache directory; library sources stay unopenable");
        }
        root
    });
}

pub fn cache_root() -> Option<&'static Path> {
    CACHE_ROOT.get()?.as_deref()
}

/// A `jar:` URI split into its archive path and (decoded) entry path.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct JarUri<'a> {
    /// Everything up to and including `!/`, verbatim.
    pub prefix: &'a str,
    pub archive: PathBuf,
    pub entry: String,
}

pub(crate) fn parse_jar_uri(uri: &str) -> Option<JarUri<'_>> {
    let rest = uri.strip_prefix("jar:")?;
    let (archive_part, entry) = rest.split_once("!/")?;
    let archive = file_uri_to_path(&format!("file:{archive_part}"))?;
    let prefix = &uri[..uri.len() - entry.len()];
    let entry = percent_decode_str(entry).decode_utf8().ok()?.into_owned();
    (!entry.is_empty()).then_some(JarUri {
        prefix,
        archive,
        entry,
    })
}

/// Rewrite every `jar:` URI field in `message` whose entry is a source file
/// into the `file://` URI of its extracted copy. Returns whether anything
/// changed.
pub fn materialize_in(message: &mut Value, root: &Path) -> bool {
    let mut sources = HashMap::<String, String>::new();
    rewrite_fields(message, URI_KEYS, &mut |uri| {
        if !uri.starts_with("jar:") {
            return None;
        }
        if let Some(file_uri) = sources.get(uri) {
            return Some(file_uri.clone());
        }
        let file_uri = materialize_uri(uri, root)?;
        sources.insert(uri.to_owned(), file_uri.clone());
        Some(file_uri)
    })
}

/// Rewrite cached `file://` URI fields in an editor message back to the
/// `jar:` URIs the server issued.
pub fn restore_in(message: &mut Value, root: &Path) -> bool {
    rewrite_fields(message, URI_KEYS, &mut |text| {
        jar_uri_for_cached(&file_uri_to_path(text)?, root)
    })
}

/// Extract the source behind a `jar:` URI the server issued and return its
/// cached `file://` URI.
pub fn materialize_uri(uri: &str, root: &Path) -> Option<String> {
    materialize(uri, root, true)
}

/// Like [`materialize_uri`], for a `jar:` URI the proxy built itself (e.g. a
/// normalized Javadoc link). Its spelling of the archive may differ from the
/// server's, so it is never recorded for mapping files back.
pub fn materialize_synthesized_uri(uri: &str, root: &Path) -> Option<String> {
    materialize(uri, root, false)
}

fn materialize(uri: &str, root: &Path, record_prefix: bool) -> Option<String> {
    if !uri.starts_with("jar:") || is_known_miss(uri, None) {
        return None;
    }
    let Some(jar) = parse_jar_uri(uri) else {
        remember_miss(uri, None, Miss::Permanent);
        return None;
    };
    if jar.entry.ends_with(".class") {
        // Compiled-only library: no source to show. Left as-is for now.
        lsp_info!("[library] no source for compiled entry {uri}");
        remember_miss(uri, None, Miss::Permanent);
        return None;
    }
    let Some(relative) = safe_relative_path(&jar.entry) else {
        remember_miss(uri, None, Miss::Permanent);
        return None;
    };
    // A missing archive (e.g. a sources jar still being downloaded) may
    // appear later.
    let Some(archive) = FileStamp::of(&jar.archive) else {
        remember_miss(uri, None, Miss::Transient);
        return None;
    };
    if is_known_miss(uri, Some(archive)) {
        return None;
    }
    if let Some(file_uri) = reuse_extracted(uri, archive, record_prefix) {
        return Some(file_uri);
    }
    match extract(&jar, &relative, archive, root, record_prefix) {
        Ok(extracted) => {
            let file_uri = extracted.file_uri.clone();
            remember_extracted(uri, extracted);
            Some(file_uri)
        }
        Err(miss) => {
            remember_miss(uri, Some(archive), miss);
            None
        }
    }
}

/// Why an entry could not be materialized.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Miss {
    /// Follows from the archive's contents: not retried until it changes.
    Permanent,
    /// I/O failure: retried after [`RETRY_AFTER`].
    Transient,
}

/// Identity of a source archive or extracted file, including replacements at the same path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: u128,
    #[cfg(unix)]
    inode: u64,
}

impl FileStamp {
    fn of(path: &Path) -> Option<Self> {
        let metadata = fs::metadata(path).ok()?;
        Some(Self {
            len: metadata.len(),
            modified: modified_nanos(&metadata),
            #[cfg(unix)]
            inode: std::os::unix::fs::MetadataExt::ino(&metadata),
        })
    }
}

fn modified_nanos(metadata: &fs::Metadata) -> u128 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
}

/// A `jar:` URI this process extracted.
#[derive(Clone, Debug)]
struct Extracted {
    archive: FileStamp,
    target: PathBuf,
    size: u64,
    crc: u32,
    file_uri: String,
    prefix_recorded: bool,
}

fn extracted() -> &'static Mutex<HashMap<String, Extracted>> {
    static EXTRACTED: OnceLock<Mutex<HashMap<String, Extracted>>> = OnceLock::new();
    EXTRACTED.get_or_init(Default::default)
}

fn remember_extracted(uri: &str, entry: Extracted) {
    misses().lock().unwrap().remove(uri);
    insert_bounded(
        &mut extracted().lock().unwrap(),
        MAX_EXTRACTED,
        uri.to_string(),
        entry,
    );
}

/// The cached copy of a URI extracted earlier, without opening the archive,
/// if neither the archive nor the copy changed since.
fn reuse_extracted(uri: &str, archive: FileStamp, record_prefix: bool) -> Option<String> {
    let known = extracted().lock().unwrap().get(uri).cloned()?;
    (known.archive == archive
        && (known.prefix_recorded || !record_prefix)
        && is_verified_copy(&known.target, archive, known.size, known.crc))
    .then_some(known.file_uri)
}

fn extract(
    jar: &JarUri<'_>,
    relative: &Path,
    archive: FileStamp,
    root: &Path,
    record_prefix: bool,
) -> Result<Extracted, Miss> {
    let archive_dir = root.join(ENTRY_CACHE).join(archive_key(&jar.archive));
    // ZIP entry names stay distinct on case-insensitive filesystems.
    let target = archive_dir.join(sha1_hex(&jar.entry)).join(relative);

    // Inflate under the archive's lock; write the copy after releasing it.
    let (size, crc, content) = with_archive(&jar.archive, archive, |zip| {
        let mut entry = zip.by_name(&jar.entry).map_err(|error| {
            lsp_info!(
                "[library] {} not in {}: {error}",
                jar.entry,
                jar.archive.display()
            );
            miss_for_zip_error(&error)
        })?;
        let (size, crc) = (entry.size(), entry.crc32());
        let content = if is_verified_copy(&target, archive, size, crc) {
            None
        } else {
            Some(read_bounded(&mut entry, &jar.entry)?)
        };
        Ok((size, crc, content))
    })?;
    if let Some(content) = content {
        write_read_only(&target, &content).ok_or(Miss::Transient)?;
        mark_verified(&target, archive, size, crc);
    }

    if record_prefix {
        record_jar_prefix(&archive_dir, jar.prefix).ok_or(Miss::Transient)?;
    }
    Ok(Extracted {
        archive,
        file_uri: path_to_file_uri(&target),
        target,
        size,
        crc,
        prefix_recorded: record_prefix,
    })
}

/// Store the server's spelling of an archive's `jar:` prefix, which
/// [`jar_uri_for_cached`] uses to map cached files back. The latest spelling
/// the server used wins.
fn record_jar_prefix(archive_dir: &Path, prefix: &str) -> Option<()> {
    let prefix_file = archive_dir.join(PREFIX_FILE);
    if fs::read_to_string(&prefix_file).is_ok_and(|existing| existing == prefix) {
        return Some(());
    }
    write_read_only(&prefix_file, prefix.as_bytes())
}

/// Map a cached file back to the `jar:` URI the server issued.
pub fn jar_uri_for_cached(path: &Path, root: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let mut components = relative.components();
    let first = components.next()?;
    let archive_dir = if first.as_os_str() == ENTRY_CACHE {
        let key = components.next()?;
        components.next()?;
        root.join(ENTRY_CACHE).join(key)
    } else {
        // Files opened by an earlier proxy use the archive hash directly under the root.
        root.join(first)
    };
    let entry: Vec<_> = components
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    if entry.is_empty() {
        return None;
    }
    let prefix = read_jar_prefix(&archive_dir.join(PREFIX_FILE))?;
    let entry = entry
        .iter()
        .map(|segment| percent_encoding::utf8_percent_encode(segment, ENTRY_ENCODE_SET).to_string())
        .collect::<Vec<_>>()
        .join("/");
    Some(format!("{}{entry}", prefix.trim_end_matches('\n')))
}

/// The contents of a `.jar-prefix` file. Editor requests on an open library
/// file all need it, so it is remembered until the file changes (another
/// proxy may record a new spelling).
fn read_jar_prefix(prefix_file: &Path) -> Option<String> {
    static PREFIXES: OnceLock<Mutex<HashMap<PathBuf, (FileStamp, String)>>> = OnceLock::new();
    let prefixes = PREFIXES.get_or_init(Default::default);
    let stamp = FileStamp::of(prefix_file)?;
    if let Some((known, prefix)) = prefixes.lock().unwrap().get(prefix_file) {
        if *known == stamp {
            return Some(prefix.clone());
        }
    }
    let prefix = fs::read_to_string(prefix_file).ok()?;
    insert_bounded(
        &mut prefixes.lock().unwrap(),
        MAX_OPEN_ARCHIVES * 64,
        prefix_file.to_path_buf(),
        (stamp, prefix.clone()),
    );
    Some(prefix)
}

/// Characters percent-encoded in an entry path when rebuilding a `jar:` URI:
/// Zed's set plus `^` and `|`, which the server's (Java) URIs encode too.
const ENTRY_ENCODE_SET: &percent_encoding::AsciiSet = &ZED_PATH_ENCODE_SET.add(b'^').add(b'|');

/// Cache directory name for an archive. Keyed by path alone: contents
/// changes are caught by verifying each copy, and a file in the cache must
/// always map back to the same `jar:` URI.
fn archive_key(archive: &Path) -> String {
    sha1_hex(&archive.display().to_string())
}

type Archive = zip::ZipArchive<BufReader<File>>;

struct OpenArchive {
    identity: FileStamp,
    zip: Archive,
}

/// A cache slot for one archive. Each has its own lock, so different
/// archives are read in parallel; the table lock is held only to find a slot.
struct ArchiveSlot {
    archive: Arc<Mutex<Option<OpenArchive>>>,
    last_used: u64,
}

/// Run `f` with the opened archive, reusing a cached handle when the archive
/// has not changed.
fn with_archive<T>(
    archive: &Path,
    identity: FileStamp,
    f: impl FnOnce(&mut Archive) -> Result<T, Miss>,
) -> Result<T, Miss> {
    static OPEN: OnceLock<Mutex<HashMap<PathBuf, ArchiveSlot>>> = OnceLock::new();
    static CLOCK: AtomicU64 = AtomicU64::new(0);
    let slot = {
        let mut open = OPEN.get_or_init(Default::default).lock().unwrap();
        if open.len() >= MAX_OPEN_ARCHIVES && !open.contains_key(archive) {
            let least_recent = open
                .iter()
                .min_by_key(|(_, slot)| slot.last_used)
                .map(|(path, _)| path.clone());
            if let Some(path) = least_recent {
                open.remove(&path);
            }
        }
        let slot = open
            .entry(archive.to_path_buf())
            .or_insert_with(|| ArchiveSlot {
                archive: Arc::default(),
                last_used: 0,
            });
        slot.last_used = CLOCK.fetch_add(1, Ordering::Relaxed);
        Arc::clone(&slot.archive)
    };
    let mut slot = slot.lock().unwrap();
    if !slot.as_ref().is_some_and(|open| open.identity == identity) {
        *slot = None;
        let file = File::open(archive).map_err(|error| {
            lsp_warn!("[library] cannot open {}: {error}", archive.display());
            Miss::Transient
        })?;
        let zip = zip::ZipArchive::new(BufReader::new(file)).map_err(|error| {
            lsp_warn!("[library] not a zip {}: {error}", archive.display());
            miss_for_zip_error(&error)
        })?;
        *slot = Some(OpenArchive { identity, zip });
    }
    f(&mut slot.as_mut().ok_or(Miss::Transient)?.zip)
}

fn miss_for_zip_error(error: &zip::result::ZipError) -> Miss {
    match error {
        zip::result::ZipError::Io(_) => Miss::Transient,
        _ => Miss::Permanent,
    }
}

#[derive(Clone, Copy, Debug)]
struct KnownMiss {
    /// Archive state the miss was observed with (`None`: does not depend on it).
    archive: Option<FileStamp>,
    /// When a transient miss may be retried.
    retry_at: Option<Instant>,
}

fn misses() -> &'static Mutex<HashMap<String, KnownMiss>> {
    static MISSES: OnceLock<Mutex<HashMap<String, KnownMiss>>> = OnceLock::new();
    MISSES.get_or_init(Default::default)
}

/// Whether `uri` is known not to resolve, given the archive's current state
/// (`None` before it is known).
fn is_known_miss(uri: &str, archive: Option<FileStamp>) -> bool {
    misses().lock().unwrap().get(uri).is_some_and(|miss| {
        miss.retry_at
            .is_none_or(|retry_at| Instant::now() < retry_at)
            && (miss.archive.is_none() || miss.archive == archive)
    })
}

fn remember_miss(uri: &str, archive: Option<FileStamp>, miss: Miss) {
    let retry_at = (miss == Miss::Transient).then(|| Instant::now() + RETRY_AFTER);
    insert_bounded(
        &mut misses().lock().unwrap(),
        MAX_MISSES,
        uri.to_string(),
        KnownMiss { archive, retry_at },
    );
}

/// A copy known to be intact, and the state it was verified in.
#[derive(Clone, Copy, Debug)]
struct Verified {
    archive: FileStamp,
    size: u64,
    crc: u32,
    stamp: FileStamp,
}

fn verified() -> &'static Mutex<HashMap<PathBuf, Verified>> {
    static VERIFIED: OnceLock<Mutex<HashMap<PathBuf, Verified>>> = OnceLock::new();
    VERIFIED.get_or_init(Default::default)
}

fn mark_verified(target: &Path, archive: FileStamp, size: u64, crc: u32) {
    let Some(stamp) = FileStamp::of(target) else {
        return;
    };
    insert_bounded(
        &mut verified().lock().unwrap(),
        MAX_EXTRACTED,
        target.to_path_buf(),
        Verified {
            archive,
            size,
            crc,
            stamp,
        },
    );
}

/// Insert into a memo table, starting over once it holds `cap` entries.
fn insert_bounded<K: Eq + std::hash::Hash, V>(
    map: &mut HashMap<K, V>,
    cap: usize,
    key: K,
    value: V,
) {
    if map.len() >= cap {
        map.clear();
    }
    map.insert(key, value);
}

/// Check the cached copy's contents when its file stamp or archive identity changes.
fn is_verified_copy(target: &Path, archive: FileStamp, size: u64, crc: u32) -> bool {
    let Some(stamp) = FileStamp::of(target) else {
        return false;
    };
    let known = verified().lock().unwrap().get(target).copied();
    if known.is_some_and(|known| {
        known.archive == archive && known.size == size && known.crc == crc && known.stamp == stamp
    }) {
        return true;
    }
    let intact =
        stamp.len == size && fs::read(target).is_ok_and(|content| crc32fast::hash(&content) == crc);
    if intact {
        mark_verified(target, archive, size, crc);
    }
    intact
}

/// Reject entry paths that could escape the cache directory.
fn safe_relative_path(entry: &str) -> Option<PathBuf> {
    let path = Path::new(entry);
    path.components()
        .all(|component| matches!(component, Component::Normal(_)))
        .then(|| path.to_path_buf())
}

/// Read an entry, enforcing [`MAX_ENTRY_BYTES`] on the *inflated* data: the
/// declared size can lie, and the CRC is only checked after inflating.
fn read_bounded(entry: &mut impl Read, name: &str) -> Result<Vec<u8>, Miss> {
    let mut content = Vec::new();
    entry
        .take(MAX_ENTRY_BYTES + 1)
        .read_to_end(&mut content)
        .map_err(|error| {
            lsp_warn!("[library] cannot read {name}: {error}");
            // A corrupt entry (bad checksum or deflate stream) stays corrupt
            // until the archive changes.
            if error.kind() == io::ErrorKind::InvalidData {
                Miss::Permanent
            } else {
                Miss::Transient
            }
        })?;
    if content.len() as u64 > MAX_ENTRY_BYTES {
        lsp_warn!("[library] skipping oversized entry {name}");
        return Err(Miss::Permanent);
    }
    Ok(content)
}

/// Atomically (re)place `target` with `content` and mark it read-only, so an
/// accidental edit in the editor cannot be saved over the extracted source.
fn write_read_only(target: &Path, content: &[u8]) -> Option<()> {
    let options = WriteOptions {
        read_only: true,
        sync: false,
    };
    match write_atomically(target, content, options) {
        Ok(()) => Some(()),
        // Another proxy may have won the race with an identical copy. Any
        // other file at `target` is stale and must not be served.
        Err(_) if fs::read(target).is_ok_and(|existing| existing == content) => Some(()),
        Err(error) => {
            lsp_warn!("[library] cannot write {}: {error}", target.display());
            None
        }
    }
}

#[cfg(test)]
fn expire_misses() {
    for miss in misses().lock().unwrap().values_mut() {
        if miss.retry_at.is_some() {
            miss.retry_at = Some(Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxy_common::fs::make_writable;
    use serde_json::json;
    use std::io::Write;

    fn temp_dir(label: &str) -> PathBuf {
        proxy_common::test_util::unique_temp_dir(&format!("library-sources-{label}"))
    }

    fn remove_dir(dir: &Path) {
        // Extracted files are read-only; Windows refuses to delete those.
        for entry in walk(dir) {
            make_writable(&entry);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(walk(&path));
            }
            out.push(path);
        }
        out
    }

    fn make_zip(path: &Path, entries: &[(&str, &str)]) {
        let mut writer = zip::ZipWriter::new(File::create(path).unwrap());
        for (name, content) in entries {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(content.as_bytes()).unwrap();
        }
        writer.finish().unwrap();
    }

    fn jar_uri(archive: &Path, entry: &str) -> String {
        format!(
            "jar:{}!/{entry}",
            path_to_file_uri(archive).strip_prefix("file:").unwrap()
        )
    }

    fn materialized_content(uri: &str, root: &Path) -> Option<String> {
        let file_uri = materialize_uri(uri, root)?;
        fs::read_to_string(file_uri_to_path(&file_uri).unwrap()).ok()
    }

    #[test]
    fn parses_jdk_src_zip_uri() {
        let jar = parse_jar_uri("jar:///Users/me/jdk/lib/src.zip!/java.base/java/lang/System.java")
            .unwrap();
        assert_eq!(jar.archive, PathBuf::from("/Users/me/jdk/lib/src.zip"));
        assert_eq!(jar.entry, "java.base/java/lang/System.java");
        assert_eq!(jar.prefix, "jar:///Users/me/jdk/lib/src.zip!/");
        assert_eq!(
            parse_jar_uri("jar:///a.zip!/a/My%20File.java")
                .unwrap()
                .entry,
            "a/My File.java"
        );
        assert!(parse_jar_uri("file:///a.java").is_none());
        assert!(parse_jar_uri("jar:///a.zip!/").is_none());
    }

    #[test]
    fn materializes_locations_and_restores_requests() {
        let dir = temp_dir("roundtrip");
        let root = dir.join("cache");
        let archive = dir.join("src.zip");
        make_zip(
            &archive,
            &[("java.base/java/lang/System.java", "class System {}")],
        );
        let uri = jar_uri(&archive, "java.base/java/lang/System.java");

        let mut response = json!({
            "id": 1,
            "result": [{ "targetUri": uri, "targetRange": {} }]
        });
        assert!(materialize_in(&mut response, &root));
        let file_uri = response["result"][0]["targetUri"]
            .as_str()
            .unwrap()
            .to_string();
        let path = file_uri_to_path(&file_uri).unwrap();
        assert!(path.ends_with("java/lang/System.java"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "class System {}");
        assert!(fs::metadata(&path).unwrap().permissions().readonly());

        let mut request = json!({
            "method": "textDocument/hover",
            "params": { "textDocument": { "uri": file_uri } }
        });
        assert!(restore_in(&mut request, &root));
        assert_eq!(request["params"]["textDocument"]["uri"], json!(uri));

        remove_dir(&dir);
    }

    #[test]
    fn edited_copies_are_replaced_from_the_archive() {
        let dir = temp_dir("verify");
        let root = dir.join("cache");
        let archive = dir.join("src.zip");
        make_zip(&archive, &[("a/B.java", "class B {}")]);
        let uri = jar_uri(&archive, "a/B.java");
        let path = file_uri_to_path(&materialize_uri(&uri, &root).unwrap()).unwrap();

        // An edit saved by another process changes the file, so the copy is
        // verified again instead of being trusted.
        make_writable(&path);
        fs::write(&path, "class B { int edited; }").unwrap();

        materialize_uri(&uri, &root).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "class B {}");
        remove_dir(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn replacing_an_archive_with_the_same_size_and_mtime_refreshes_sources() {
        let dir = temp_dir("same-metadata");
        let root = dir.join("cache");
        let archive = dir.join("src.zip");
        let replacement = dir.join("new.zip");
        let entry = "a/B.java";
        let uri = jar_uri(&archive, entry);
        make_zip(&archive, &[(entry, "class B { int x; }")]);
        assert_eq!(
            materialized_content(&uri, &root).as_deref(),
            Some("class B { int x; }")
        );

        let old = fs::metadata(&archive).unwrap();
        make_zip(&replacement, &[(entry, "class B { int y; }")]);
        let file = File::options().write(true).open(&replacement).unwrap();
        file.set_modified(old.modified().unwrap()).unwrap();
        let new = file.metadata().unwrap();
        assert_eq!(new.len(), old.len());
        assert_eq!(new.modified().unwrap(), old.modified().unwrap());
        fs::rename(&replacement, &archive).unwrap();

        assert_eq!(
            materialized_content(&uri, &root).as_deref(),
            Some("class B { int y; }")
        );
        remove_dir(&dir);
    }

    #[test]
    fn replaced_archives_keep_one_cached_file_per_entry() {
        let dir = temp_dir("replaced");
        let root = dir.join("cache");
        let archive = dir.join("src.zip");
        make_zip(&archive, &[("a/B.java", "class B {}")]);
        let uri = jar_uri(&archive, "a/B.java");
        let first = materialize_uri(&uri, &root).unwrap();

        // The archive is upgraded in place, e.g. by a JDK patch release.
        make_zip(&archive, &[("a/B.java", "class B { int upgraded; }")]);
        let second = materialize_uri(&uri, &root).unwrap();

        assert_eq!(first, second);
        let path = file_uri_to_path(&second).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "class B { int upgraded; }"
        );
        assert_eq!(
            jar_uri_for_cached(&file_uri_to_path(&second).unwrap(), &root),
            Some(uri)
        );
        remove_dir(&dir);
    }

    #[test]
    fn failed_lookups_are_retried_once_the_archive_changes() {
        let dir = temp_dir("retry");
        let root = dir.join("cache");
        let archive = dir.join("lib-sources.jar");
        let uri = jar_uri(&archive, "a/B.java");

        // Not downloaded yet: retried after a short delay.
        assert_eq!(materialize_uri(&uri, &root), None);
        make_zip(&archive, &[("a/B.java", "class B {}")]);
        expire_misses();
        assert!(materialize_uri(&uri, &root).is_some());

        // Half written: retried as soon as the archive changes.
        let other = dir.join("other-sources.jar");
        let other_uri = jar_uri(&other, "a/C.java");
        fs::write(&other, b"PK\x03\x04 truncated").unwrap();
        assert_eq!(materialize_uri(&other_uri, &root), None);
        make_zip(&other, &[("a/C.java", "class C {}")]);
        assert_eq!(
            materialized_content(&other_uri, &root).as_deref(),
            Some("class C {}")
        );
        remove_dir(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn stale_copies_are_never_served_when_replacing_them_fails() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("stale");
        let root = dir.join("cache");
        let archive = dir.join("src.zip");
        make_zip(&archive, &[("a/B.java", "class B {}")]);
        let uri = jar_uri(&archive, "a/B.java");
        let path = file_uri_to_path(&materialize_uri(&uri, &root).unwrap()).unwrap();
        make_writable(&path);
        fs::write(&path, "class B { int edited; }").unwrap();

        // The replacement cannot be written (no space, no permission, ...).
        let entry_dir = path.parent().unwrap().to_path_buf();
        fs::set_permissions(&entry_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let served = materialized_content(&uri, &root);
        fs::set_permissions(&entry_dir, fs::Permissions::from_mode(0o755)).unwrap();
        // `None`, or the archive's content when permissions are not enforced
        // (e.g. running as root) — never the edited copy.
        assert!(served.is_none() || served.as_deref() == Some("class B {}"));

        expire_misses();
        assert_eq!(
            materialized_content(&uri, &root).as_deref(),
            Some("class B {}")
        );
        remove_dir(&dir);
    }

    #[test]
    fn entries_differing_only_in_case_are_served_correctly() {
        let dir = temp_dir("case");
        let root = dir.join("cache");
        let archive = dir.join("src.zip");
        make_zip(
            &archive,
            &[
                ("a/Foo.java", "class Foo {}"),
                ("a/FOO.java", "class FOO { int x; }"),
            ],
        );
        let foo = jar_uri(&archive, "a/Foo.java");
        let upper = jar_uri(&archive, "a/FOO.java");
        let lower_path = file_uri_to_path(&materialize_uri(&foo, &root).unwrap()).unwrap();
        let upper_path = file_uri_to_path(&materialize_uri(&upper, &root).unwrap()).unwrap();
        assert!(!lower_path
            .to_string_lossy()
            .eq_ignore_ascii_case(&upper_path.to_string_lossy()));
        assert_eq!(fs::read_to_string(&lower_path).unwrap(), "class Foo {}");
        assert_eq!(
            fs::read_to_string(&upper_path).unwrap(),
            "class FOO { int x; }"
        );
        assert_eq!(jar_uri_for_cached(&lower_path, &root), Some(foo));
        assert_eq!(jar_uri_for_cached(&upper_path, &root), Some(upper));
        remove_dir(&dir);
    }

    #[test]
    fn restores_uris_for_files_opened_from_the_original_cache_layout() {
        let dir = temp_dir("old-layout");
        let legacy = dir.join(archive_key(Path::new("src.zip")));
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join(PREFIX_FILE), "jar:///jdk/src.zip!/").unwrap();
        assert_eq!(
            jar_uri_for_cached(&legacy.join("java/lang/String.java"), &dir).as_deref(),
            Some("jar:///jdk/src.zip!/java/lang/String.java")
        );
        remove_dir(&dir);
    }

    #[test]
    fn synthesized_uris_do_not_record_the_archive_prefix() {
        let dir = temp_dir("prefix");
        let root = dir.join("cache");
        let archive = dir.join("lib-sources.jar");
        make_zip(
            &archive,
            &[
                ("a/B.java", "class B {}"),
                ("a/doc-files/B.html", "<p>B</p>"),
            ],
        );
        // The proxy's own spelling of the archive path differs from the
        // server's (here: an encoded `-`), but names the same file.
        let synthesized = jar_uri(&archive, "a/doc-files/B.html").replacen('-', "%2D", 1);
        assert!(materialize_synthesized_uri(&synthesized, &root).is_some());

        let uri = jar_uri(&archive, "a/B.java");
        let file_uri = materialize_uri(&uri, &root).unwrap();
        assert_eq!(
            jar_uri_for_cached(&file_uri_to_path(&file_uri).unwrap(), &root),
            Some(uri)
        );
        remove_dir(&dir);
    }

    #[test]
    fn repeated_sources_are_revalidated_on_the_next_reply() {
        let dir = temp_dir("repeated");
        let root = dir.join("cache");
        let archive = dir.join("src.zip");
        make_zip(&archive, &[("A.java", "class A {}")]);
        let uri = jar_uri(&archive, "A.java");
        let reply = json!([{ "uri": uri }, { "targetUri": uri }]);
        let mut first = reply.clone();
        assert!(materialize_in(&mut first, &root));
        assert_eq!(first[0]["uri"], first[1]["targetUri"]);
        let path = file_uri_to_path(first[0]["uri"].as_str().unwrap()).unwrap();
        make_writable(&path);
        fs::remove_file(&path).unwrap();
        let mut next = reply;
        assert!(materialize_in(&mut next, &root));
        assert_eq!(first, next);
        assert_eq!(fs::read_to_string(path).unwrap(), "class A {}");
        remove_dir(&dir);
    }

    #[test]
    fn only_uri_fields_are_rewritten() {
        let dir = temp_dir("fields");
        let root = dir.join("cache");
        let archive = dir.join("src.zip");
        make_zip(&archive, &[("a/B.java", "class B {}")]);
        let uri = jar_uri(&archive, "a/B.java");
        let mut message = json!({
            "result": {
                "newText": uri,
                "insertText": uri,
                "items": [{ "uri": uri }]
            }
        });
        assert!(materialize_in(&mut message, &root));
        assert_eq!(message["result"]["newText"], json!(uri));
        assert_eq!(message["result"]["insertText"], json!(uri));
        assert_ne!(message["result"]["items"][0]["uri"], json!(uri));
        remove_dir(&dir);
    }

    #[test]
    fn leaves_compiled_and_missing_entries_alone() {
        let dir = temp_dir("skip");
        let root = dir.join("cache");
        let archive = dir.join("lib.jar");
        make_zip(&archive, &[("a/B.class", "\u{ca}\u{fe}")]);
        let mut message = json!([
            { "uri": jar_uri(&archive, "a/B.class") },
            { "uri": jar_uri(&archive, "a/Missing.java") },
            { "uri": "plain text with jar: inside" },
        ]);
        let before = message.clone();
        assert!(!materialize_in(&mut message, &root));
        assert_eq!(message, before);
        assert!(is_known_miss(
            &jar_uri(&archive, "a/Missing.java"),
            FileStamp::of(&archive)
        ));
        remove_dir(&dir);
    }

    #[test]
    fn oversized_inflated_entries_are_rejected() {
        let data = vec![b'x'; (MAX_ENTRY_BYTES + 10) as usize];
        assert_eq!(
            read_bounded(&mut data.as_slice(), "big"),
            Err(Miss::Permanent)
        );
        let small = b"class A {}".to_vec();
        assert_eq!(read_bounded(&mut small.as_slice(), "a").unwrap(), small);
    }

    #[test]
    fn rejects_entries_escaping_the_cache() {
        assert!(safe_relative_path("../../etc/passwd").is_none());
        assert!(safe_relative_path("/abs/path.java").is_none());
        assert!(safe_relative_path("a/b/C.java").is_some());
    }
}
