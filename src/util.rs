use proxy_common::fs::{WriteOptions, write_atomically};
use regex::Regex;
use serde::{Deserialize, Serialize, Serializer};
use std::{
    env::current_dir,
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use zed_extension_api::{
    self as zed, Architecture, Command, DownloadedFileType, LanguageServerId,
    LanguageServerInstallationStatus, Os, Worktree, current_platform,
    http_client::{HttpMethod, HttpRequest, fetch},
    serde_json::Value,
    set_language_server_installation_status,
};

use crate::{
    config::{CheckUpdates, get_check_updates, get_java_home, is_java_autodownload},
    jdk::Jdk,
};

// Errors
const CURR_DIR_ERROR: &str = "Could not get current dir";
const DIR_ENTRY_LOAD_ERROR: &str = "Failed to load directory entry";
const DIR_ENTRY_RM_ERROR: &str = "Failed to remove directory entry";
const ENTRY_TYPE_ERROR: &str = "Could not determine entry type";
const FILE_ENTRY_RM_ERROR: &str = "Failed to remove file entry";
const PATH_TO_STR_ERROR: &str = "Failed to convert path to string";
const JAVA_EXEC_ERROR: &str = "Failed to convert Java executable path to string";
const JAVA_VERSION_ERROR: &str = "Failed to determine Java major version";
const JAVA_EXEC_NOT_FOUND_ERROR: &str = "Could not find Java executable in JAVA_HOME or on PATH";
const TAG_RETRIEVAL_ERROR: &str = "Failed to fetch GitHub tags";
const TAG_RESPONSE_ERROR: &str = "Failed to deserialize GitHub tags response";
const TAG_UNEXPECTED_FORMAT_ERROR: &str = "Malformed GitHub tags response";
const PATH_IS_NOT_DIR: &str = "File exists but is not a path";
const NO_LOCAL_INSTALL_NEVER_ERROR: &str =
    "Update checks disabled (never) and no local installation found";
const NO_LOCAL_INSTALL_ONCE_ERROR: &str =
    "Update check already performed once and no local installation found";

pub const UPDATE_CHECK_MARKER: &str = ".update_checked";
const UPDATE_CHECK_TTL_SECONDS: u64 = 24 * 60 * 60;

#[derive(Debug, Deserialize, Serialize)]
struct UpdateCheckRecord {
    version: String,
    checked_at_unix_seconds: u64,
}

/// Create a Path if it does not exist
///
/// **Errors** if a file that is not a path exists at the location or read/write access failed for the location
///
///# Arguments
/// * [`path`] the path to create
///
///# Returns
///
/// Ok(()) if the path exists or was created successfully
pub fn create_path_if_not_exists<P: AsRef<Path>>(path: P) -> zed::Result<()> {
    let path_ref = path.as_ref();
    match fs::metadata(path_ref) {
        Ok(metadata) => {
            if metadata.is_dir() {
                Ok(())
            } else {
                Err(format!("{PATH_IS_NOT_DIR}: {path_ref:?}"))
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(path_ref).map_err(|e| e.to_string())
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Return the default update-check record path for a component install directory.
pub fn update_check_path(component_name: &str) -> PathBuf {
    PathBuf::from(component_name).join(UPDATE_CHECK_MARKER)
}

/// Return whether an update-check marker exists, regardless of its format or contents.
pub fn has_checked_once(update_check_path: &Path) -> bool {
    update_check_path.exists()
}

/// Return the recorded version when its successful remote check is less than 24 hours old.
pub fn fresh_cached_version(update_check_path: &Path) -> Option<String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    fresh_cached_version_at(update_check_path, now)
}

/// Return a cached version relative to an explicit time, primarily to make TTL
/// boundary behavior deterministic in tests.
fn fresh_cached_version_at(update_check_path: &Path, now: u64) -> Option<String> {
    let record =
        serde_json::from_slice::<UpdateCheckRecord>(&fs::read(update_check_path).ok()?).ok()?;
    let age = now.checked_sub(record.checked_at_unix_seconds)?;

    if !record.version.is_empty() && age < UPDATE_CHECK_TTL_SECONDS {
        Some(record.version)
    } else {
        None
    }
}

/// Atomically record the version and current time of a successful remote update check.
pub fn record_successful_update_check(update_check_path: &Path, version: &str) -> zed::Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|err| format!("System clock is before the Unix epoch: {err}"))?
        .as_secs();
    record_successful_update_check_at(update_check_path, version, now)
}

/// Serialize an update-check record using an explicit timestamp and replace the
/// previous record through a temporary sibling file.
fn record_successful_update_check_at(
    update_check_path: &Path,
    version: &str,
    now: u64,
) -> zed::Result<()> {
    if let Some(parent) = update_check_path.parent() {
        create_path_if_not_exists(parent)
            .map_err(|err| format!("Failed to create update-check directory {parent:?}: {err}"))?;
    }

    let record = UpdateCheckRecord {
        version: version.to_string(),
        checked_at_unix_seconds: now,
    };
    let contents = serde_json::to_vec(&record)
        .map_err(|err| format!("Failed to serialize update-check record: {err}"))?;
    replace_update_check_record(update_check_path, &contents)
}

/// Write and sync the record atomically, so an interrupted write never leaves
/// partial JSON.
fn replace_update_check_record(update_check_path: &Path, contents: &[u8]) -> zed::Result<()> {
    let options = WriteOptions {
        read_only: false,
        sync: true,
    };
    write_atomically(update_check_path, contents, options).map_err(|err| {
        format!("Failed to replace update-check record {update_check_path:?}: {err}")
    })
}

/// Expand a leading Unix home-directory component using the worktree's shell environment.
pub fn expand_home_path(worktree: &Worktree, path: String) -> zed::Result<String> {
    expand_home(path, zed::current_platform().0, || {
        worktree
            .shell_env()
            .into_iter()
            .find(|(key, _)| key == "HOME")
            .map(|(_, value)| value)
    })
}

pub(crate) fn expand_home(
    path: String,
    os: Os,
    home: impl FnOnce() -> Option<String>,
) -> zed::Result<String> {
    if os == Os::Windows || (path != "~" && !path.starts_with("~/")) {
        return Ok(path);
    }
    let home = home()
        .filter(|home| !home.is_empty())
        .ok_or_else(|| format!("Cannot expand {path}: HOME is unset or empty"))?;
    if path == "~" {
        return Ok(home);
    }
    Ok(format!("{}{}", home.trim_end_matches('/'), &path[1..]))
}

/// The value of `key` in a worktree's shell environment.
pub fn shell_env_var<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env.iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

/// Get the extension current directory
///
/// # Returns
///
/// The [`PathBuf`] of the extension directory
///
/// # Errors
///
/// This functoin will return an error if it was not possible to retrieve the current directory
pub fn get_curr_dir() -> zed::Result<PathBuf> {
    current_dir().map_err(|_| CURR_DIR_ERROR.to_string())
}

/// Retrieve the path to a java exec either:
/// - defined by the user in `settings.json` under option `java_home`
/// - from PATH
/// - from JAVA_HOME
/// - from the bundled OpenJDK if option `jdk_auto_download` is true
///
/// # Arguments
///
/// * [`configuration`] a JSON object representing the user configuration
/// * [`worktree`] Zed extension worktree
///
/// # Returns
///
/// Returns the path to the java exec file
///
/// # Errors
///
/// This function will return an error if neither PATH or JAVA_HOME led
/// to a java exec file
pub fn get_java_executable(
    configuration: &Option<Value>,
    worktree: &Worktree,
    language_server_id: &LanguageServerId,
) -> zed::Result<PathBuf> {
    let java_executable_filename = get_java_exec_name();

    // Get executable from $JAVA_HOME
    if let Some(java_home) = get_java_home(configuration, worktree) {
        let java_executable = PathBuf::from(java_home)
            .join("bin")
            .join(java_executable_filename);
        return Ok(java_executable);
    }
    // If we can't, try to get it from $PATH
    if let Some(java_home) = worktree.which(java_executable_filename.as_str()) {
        return Ok(PathBuf::from(java_home));
    }

    // If the user has set the option, retrieve the latest version of Corretto (OpenJDK)
    if is_java_autodownload(configuration) {
        let mut jdk = Jdk;
        return Ok(jdk
            .get_bin_path(language_server_id, configuration, worktree)
            .map_err(|err| format!("Failed to auto-download JDK: {err}"))?
            .join(java_executable_filename));
    }

    Err(JAVA_EXEC_NOT_FOUND_ERROR.to_string())
}

/// Retrieve the executable name for Java on this platform
///
/// # Returns
///
/// Returns the executable java name
pub fn get_java_exec_name() -> String {
    platform_exec_name("java")
}

/// The single install directory shared by every native binary the extension
/// downloads. Managed binaries co-locate under the extension release tag in
/// `bin/<version>/`; root-level binaries are local development overrides.
pub const NATIVE_BIN_DIR: &str = "bin";

/// Return the release tag corresponding to the extension package version.
pub fn extension_release_version() -> String {
    format!("v{}", env!("CARGO_PKG_VERSION"))
}

/// Find a native development override or the binary matching the current extension release.
pub fn find_native_binary(executable: &str) -> Option<PathBuf> {
    find_native_binary_in(Path::new(NATIVE_BIN_DIR), executable)
}

/// Resolve a native binary within an explicit install directory for filesystem tests.
fn find_native_binary_in(install_dir: &Path, executable: &str) -> Option<PathBuf> {
    let preferred_paths = [
        install_dir.join(executable),
        install_dir
            .join(extension_release_version())
            .join(executable),
    ];
    if let Some(path) = preferred_paths
        .into_iter()
        .find(|path| fs::metadata(path).is_ok_and(|metadata| metadata.is_file()))
    {
        return Some(path);
    }

    None
}

/// The platform-specific executable file name for a binary
/// (appends `.exe` on Windows).
pub fn platform_exec_name(binary: &str) -> String {
    match current_platform().0 {
        Os::Windows => format!("{binary}.exe"),
        _ => binary.to_string(),
    }
}

/// The release-asset name and archive type for a downloaded native binary on the
/// current platform, e.g. `jdtls-proxy-darwin-aarch64.tar.gz`. The proxy and
/// the bridge ship per-platform assets under the same release with this naming;
/// only `binary` differs.
///
/// # Errors
///
/// Returns an error on an unsupported CPU architecture.
pub fn platform_asset_name(binary: &str) -> zed::Result<(String, DownloadedFileType)> {
    let (os, arch) = current_platform();
    let (os_str, file_type) = match os {
        Os::Mac => ("darwin", DownloadedFileType::GzipTar),
        Os::Linux => ("linux", DownloadedFileType::GzipTar),
        Os::Windows => ("windows", DownloadedFileType::Zip),
    };
    let arch_str = match arch {
        Architecture::Aarch64 => "aarch64",
        Architecture::X8664 => "x86_64",
        _ => return Err("Unsupported architecture".into()),
    };
    let ext = if matches!(file_type, DownloadedFileType::Zip) {
        "zip"
    } else {
        "tar.gz"
    };
    Ok((format!("{binary}-{os_str}-{arch_str}.{ext}"), file_type))
}

/// Retrieve the java major version accessible by the extension
///
/// # Arguments
///
/// * [`java_executable`] the path to a java exec file
///
/// # Returns
///
/// Returns the java major version
///
/// # Errors
///
/// This function will return an error if:
///
/// * [`java_executable`] can't be converted into a String
/// * No major version can be determined
pub fn get_java_major_version(java_executable: &PathBuf) -> zed::Result<u32> {
    let program = path_to_string(java_executable)
        .map_err(|err| format!("{JAVA_EXEC_ERROR} '{java_executable:?}': {err}"))?;
    let output_bytes = Command::new(&program)
        .arg("-version")
        .output()
        .map_err(|err| format!("Failed to execute '{program} -version': {err}"))?
        .stderr;
    let output = String::from_utf8(output_bytes)
        .map_err(|err| format!("Invalid UTF-8 in java version output: {err}"))?;

    let major_version_regex = Regex::new(r#"version\s"(?P<major>\d+)(\.\d+\.\d+(_\d+)?)?"#)
        .map_err(|err| format!("Invalid regex for Java version parsing: {err}"))?;
    let major_version = major_version_regex
        .captures_iter(&output)
        .find_map(|c| c.name("major").and_then(|m| m.as_str().parse::<u32>().ok()));

    if let Some(major_version) = major_version {
        Ok(major_version)
    } else {
        Err(JAVA_VERSION_ERROR.to_string())
    }
}

/// Retrieve the latest and second latest versions from the repo tags
///
/// # Arguments
///
/// * [`repo`] The GitHub repository from which to retrieve the tags
///
/// # Returns
///
/// A tuple containing the latest version, and optionally, the second latest version if available
///
/// # Errors
///
/// This function will return an error if:
/// * Could not fetch tags from Github
/// * Failed to deserialize response
/// * Unexpected Github response format
pub fn get_latest_versions_from_tag(
    repo: &str,
    worktree: &Worktree,
) -> zed::Result<(String, Option<String>)> {
    let mut request = HttpRequest::builder()
        .method(HttpMethod::Get)
        .url(format!("https://api.github.com/repos/{repo}/tags"));

    // Use GITHUB_TOKEN or GH_TOKEN environment variable if available
    // to avoid GitHub API rate limiting (60 req/hr unauthenticated vs 5000/hr authenticated).
    if let Some(token) = github_token(&worktree.shell_env()) {
        request = request.header("Authorization", format!("token {token}"));
    }

    let request = request
        .build()
        .map_err(|err| format!("{TAG_RETRIEVAL_ERROR}: {err}"))?;

    let tags_response_body = serde_json::from_slice::<Value>(
        &fetch(&request)
            .map_err(|err| format!("{TAG_RETRIEVAL_ERROR}: {err}"))?
            .body,
    )
    .map_err(|err| format!("{TAG_RESPONSE_ERROR}: {err}"))?;

    let latest_version = get_tag_at(&tags_response_body, 0);
    let second_version = get_tag_at(&tags_response_body, 1);

    let latest_version = latest_version.ok_or_else(|| TAG_UNEXPECTED_FORMAT_ERROR.to_string())?;

    Ok((
        latest_version.to_string(),
        second_version.map(|second| second.to_string()),
    ))
}

fn github_token(shell_env: &[(String, String)]) -> Option<&str> {
    ["GITHUB_TOKEN", "GH_TOKEN"]
        .into_iter()
        .find_map(|name| shell_env_var(shell_env, name).filter(|value| !value.is_empty()))
}

fn get_tag_at(github_tags: &Value, index: usize) -> Option<&str> {
    github_tags.as_array().and_then(|tag| {
        tag.get(index).and_then(|latest_tag| {
            latest_tag
                .get("name")
                .and_then(|tag_name| tag_name.as_str())
                .map(|val| &val[1..])
        })
    })
}

/// Converts a [`Path`] into a [`String`].
///
/// # Arguments
///
/// * `path` - The path of type `AsRef<Path>` to be converted.
///
/// # Returns
///
/// Returns a `String` representing the path.
///
/// # Errors
///
/// This function will return an error when the string conversion fails.
pub fn path_to_string<P: AsRef<Path>>(path: P) -> zed::Result<String> {
    path.as_ref()
        .to_path_buf()
        .into_os_string()
        .into_string()
        .map_err(|_| PATH_TO_STR_ERROR.to_string())
}

/// Converts a host filesystem path (Unix or Windows) to a `file://` URI
/// with proper percent-encoding.
pub fn path_to_file_uri(path: &str) -> String {
    proxy_common::uri::file_uri_from_path_string(path, !path.starts_with('/'))
}

/// Zed may open files from a proxy's navigation cache (any of `caches`) in
/// their own single-file worktree; a server rooted there has no project.
pub fn refuse_cache_worktree(
    worktree: &Worktree,
    caches: &[&str],
    server: &str,
) -> zed::Result<()> {
    let root = worktree.root_path();
    if caches
        .iter()
        .any(|cache| proxy_common::contract::in_navigation_cache(&root, cache))
    {
        return Err(format!(
            "Not starting {server} for extracted library sources ({root})"
        ));
    }
    Ok(())
}

/// Run an install step with the server showing "Downloading"; the status is
/// cleared afterwards, whether the step succeeded or not.
pub fn with_download_status<T>(
    language_server_id: &LanguageServerId,
    step: impl FnOnce() -> zed::Result<T>,
) -> zed::Result<T> {
    set_language_server_installation_status(
        language_server_id,
        &LanguageServerInstallationStatus::Downloading,
    );
    let result = step();
    set_language_server_installation_status(
        language_server_id,
        &LanguageServerInstallationStatus::None,
    );
    result
}

/// The most recently created entry of `dir` that `keep` accepts.
pub fn newest_entry(dir: &Path, keep: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| keep(path))
        .filter_map(|path| {
            let created = fs::metadata(&path).and_then(|meta| meta.created()).ok()?;
            Some((path, created))
        })
        .max_by_key(|&(_, created)| created)
        .map(|(path, _)| path)
}

/// Whether `path` is a `.jar` file.
pub fn is_jar(path: &Path) -> bool {
    path.is_file() && path.extension().and_then(|ext| ext.to_str()) == Some("jar")
}

/// Download the jar at `url` to `<prefix>/<jar_name>` unless it is there.
pub fn download_jar(
    language_server_id: &LanguageServerId,
    prefix: &Path,
    jar_name: &str,
    url: &str,
) -> zed::Result<PathBuf> {
    let jar_path = prefix.join(jar_name);
    if jar_path.is_file() {
        return Ok(jar_path);
    }
    with_download_status(language_server_id, || {
        create_path_if_not_exists(prefix)
            .map_err(|err| format!("Failed to create directory '{prefix:?}': {err}"))?;
        zed::download_file(
            url,
            &path_to_string(&jar_path)
                .map_err(|err| format!("Invalid jar path {jar_path:?}: {err}"))?,
            DownloadedFileType::Uncompressed,
        )
        .map_err(|err| format!("Failed to download {url}: {err}"))
    })?;
    Ok(jar_path)
}

/// The URL of a VS Code extension's `.vsix` on Open VSX.
pub fn open_vsx_vsix_url(publisher: &str, name: &str, version: &str) -> String {
    format!(
        "https://open-vsx.org/api/{publisher}/{name}/{version}/file/{publisher}.{name}-{version}.vsix"
    )
}

/// An unused hidden directory under `prefix` to unpack `version` into before
/// [`promote_staged`] moves it into place. Hidden names are skipped by the
/// pruning helpers, so a concurrent install's staging survives.
pub fn staging_path(prefix: &Path, version: &str) -> zed::Result<PathBuf> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|err| format!("System clock is before the Unix epoch: {err}"))?
        .as_nanos();
    let version_hash = proxy_common::contract::sha1_hex(version);
    (0..16)
        .map(|attempt| prefix.join(format!(".{version_hash}.{nonce}.{attempt}.tmp")))
        .find(|path| !path.exists())
        .ok_or_else(|| format!("Failed to allocate a staging directory for {version}"))
}

/// Validate a staged install and rename it to `install_path`. A concurrently
/// completed install wins: the redundant staged copy is removed instead.
pub fn promote_staged(
    staging_path: &Path,
    install_path: &Path,
    is_complete: impl Fn(&Path) -> bool,
    label: &str,
) -> zed::Result<()> {
    if !is_complete(staging_path) {
        return Err(format!(
            "Downloaded {label} installation is incomplete at {staging_path:?}"
        ));
    }
    let remove_staged = || {
        fs::remove_dir_all(staging_path)
            .map_err(|err| format!("Failed to remove redundant {label} staging directory: {err}"))
    };
    if is_complete(install_path) {
        return remove_staged();
    }
    if install_path.exists() {
        fs::remove_dir_all(install_path)
            .map_err(|err| format!("Failed to remove incomplete {label} installation: {err}"))?;
    }
    match fs::rename(staging_path, install_path) {
        Ok(()) => Ok(()),
        Err(_) if is_complete(install_path) => remove_staged(),
        Err(err) => Err(format!(
            "Failed to promote {label} staging directory {staging_path:?}: {err}"
        )),
    }
}

/// Whether a directory entry is hidden (update records, staging directories),
/// which the pruning helpers keep.
fn is_hidden(entry: &fs::DirEntry) -> bool {
    entry
        .file_name()
        .to_str()
        .is_some_and(|name| name.starts_with('.'))
}

/// Remove all files or directories that aren't equal to [`filename`].
///
/// This function scans the directory given by [`prefix`] and removes any
/// file or directory whose name does not exactly match [`filename`], except
/// hidden ones (update records, staging directories).
///
/// # Arguments
///
/// * [`prefix`] - The path to the directory to clean. See [`AsRef<Path>`] for supported types.
/// * [`filename`] - The name of the file to keep.
///
/// # Returns
///
/// Returns `Ok(())` on success, even if some removals fail (errors are printed to stdout).
pub fn remove_all_files_except<P: AsRef<Path>>(prefix: P, filename: &str) -> zed::Result<()> {
    let entries: Vec<_> = match fs::read_dir(prefix) {
        Ok(entries) => entries.filter_map(|e| e.ok()).collect(),
        Err(err) => {
            println!("{DIR_ENTRY_LOAD_ERROR}: {err}");
            return Err(format!("{DIR_ENTRY_LOAD_ERROR}: {err}"));
        }
    };

    for entry in entries {
        if entry.file_name().to_str() != Some(filename) && !is_hidden(&entry) {
            match entry.file_type() {
                Ok(t) => {
                    if t.is_dir()
                        && let Err(err) = fs::remove_dir_all(entry.path())
                    {
                        println!("{DIR_ENTRY_RM_ERROR}: {err}");
                    } else if t.is_file()
                        && let Err(err) = fs::remove_file(entry.path())
                    {
                        println!("{FILE_ENTRY_RM_ERROR}: {err}");
                    }
                }
                Err(type_err) => println!("{ENTRY_TYPE_ERROR}: {type_err}"),
            }
        }
    }

    Ok(())
}

/// Remove all subdirectories except the named one and hidden ones, preserving
/// root-level files.
pub fn remove_all_directories_except<P: AsRef<Path>>(
    prefix: P,
    directory_name: &str,
) -> zed::Result<()> {
    let entries = fs::read_dir(prefix).map_err(|err| format!("{DIR_ENTRY_LOAD_ERROR}: {err}"))?;

    for entry in entries.filter_map(Result::ok) {
        if entry.file_name().to_str() != Some(directory_name)
            && !is_hidden(&entry)
            && entry.file_type().is_ok_and(|file_type| file_type.is_dir())
            && let Err(err) = fs::remove_dir_all(entry.path())
        {
            println!("{DIR_ENTRY_RM_ERROR}: {err}");
        }
    }

    Ok(())
}

/// Determine whether to use local component or download based on update mode
///
/// This function handles the common update policy for managed components:
/// 1. Apply update check mode (Never/Once/Always)
/// 2. Find local installation if applicable
///
/// # Arguments
/// * `configuration` - User configuration JSON
/// * `local` - Optional path to local installation
/// * `component_name` - Component name for error messages (e.g., "jdtls", "lombok", "debugger")
/// * `update_check_path` - Component-specific update-check record
///
/// # Returns
/// * `Ok(Some(PathBuf))` - Local installation should be used
/// * `Ok(None)` - Should download
/// * `Err(String)` - Error message if resolution failed
///
/// # Errors
/// - Update mode is Never but no local installation found
/// - Update mode is Once and already checked but no local installation found
pub fn should_use_local_or_download(
    configuration: &Option<Value>,
    local: Option<PathBuf>,
    component_name: &str,
    update_check_path: &Path,
) -> zed::Result<Option<PathBuf>> {
    match get_check_updates(configuration) {
        CheckUpdates::Never => match local {
            Some(path) => Ok(Some(path)),
            None => Err(format!(
                "{NO_LOCAL_INSTALL_NEVER_ERROR} for {component_name}"
            )),
        },
        CheckUpdates::Once => {
            // If we have a local installation, use it
            if let Some(path) = local {
                return Ok(Some(path));
            }

            // If we've already checked once, don't check again
            if has_checked_once(update_check_path) {
                return Err(format!(
                    "{NO_LOCAL_INSTALL_ONCE_ERROR} for {component_name}"
                ));
            }

            // First time checking - allow download
            Ok(None)
        }
        CheckUpdates::Always => Ok(None),
    }
}

/// A type that can be deserialized from either a single string or a list of strings.
///
/// When serialized, it always produces a single string. If it was a list,
/// the elements are joined with a space, quoting elements that contain spaces.
#[derive(Deserialize, Debug, Clone)]
#[serde(untagged)]
pub enum ArgsStringOrList {
    String(String),
    List(Vec<String>),
}

impl Serialize for ArgsStringOrList {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            ArgsStringOrList::String(s) => serializer.serialize_str(s),
            ArgsStringOrList::List(l) => {
                let quoted: Vec<String> = l
                    .iter()
                    .map(|s| {
                        if s.contains(' ') {
                            format!("\"{s}\"")
                        } else {
                            s.clone()
                        }
                    })
                    .collect();
                serializer.serialize_str(&quoted.join(" "))
            }
        }
    }
}

/// Helpers shared by the workspace's tests.
#[cfg(test)]
pub use proxy_common::test_util;

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};

    use serde_json::json;

    use super::*;

    #[test]
    fn expands_only_a_leading_unix_home_component() {
        for (os, path) in [
            (Os::Linux, "/srv/a~b/server"),
            (Os::Mac, "dir/~/file"),
            (Os::Linux, "~other/server"),
            (Os::Windows, "~/server"),
            (Os::Windows, r"C:\Users\a~b"),
        ] {
            assert_eq!(
                expand_home(path.into(), os, || panic!("unexpected HOME lookup")).unwrap(),
                path
            );
        }
        assert_eq!(
            expand_home("~/a~b".into(), Os::Mac, || Some("/home/me/".into())).unwrap(),
            "/home/me/a~b"
        );
        assert_eq!(
            expand_home("~".into(), Os::Linux, || Some("/".into())).unwrap(),
            "/"
        );
        assert!(expand_home("~/server".into(), Os::Linux, || None).is_err());
    }

    #[derive(Deserialize, Serialize)]
    struct ArgsWrapper {
        args: ArgsStringOrList,
    }

    fn temporary_update_check_path(test_name: &str) -> PathBuf {
        test_util::unique_temp_dir(&format!("update-check-{test_name}")).join(UPDATE_CHECK_MARKER)
    }

    fn remove_temporary_update_check(path: &Path) {
        if let Some(parent) = path.parent() {
            let _ = fs::remove_dir_all(parent);
        }
    }

    #[test]
    fn update_check_is_fresh_for_less_than_24_hours() {
        let path = temporary_update_check_path("fresh");
        record_successful_update_check_at(&path, "1.2.3", 1_000).unwrap();

        assert_eq!(
            fresh_cached_version_at(&path, 1_000 + UPDATE_CHECK_TTL_SECONDS - 1),
            Some("1.2.3".to_string())
        );
        remove_temporary_update_check(&path);
    }

    #[test]
    fn update_check_expires_at_24_hours() {
        let path = temporary_update_check_path("expired");
        record_successful_update_check_at(&path, "1.2.3", 1_000).unwrap();

        assert_eq!(
            fresh_cached_version_at(&path, 1_000 + UPDATE_CHECK_TTL_SECONDS),
            None
        );
        remove_temporary_update_check(&path);
    }

    #[test]
    fn future_update_check_timestamp_is_stale() {
        let path = temporary_update_check_path("future");
        record_successful_update_check_at(&path, "1.2.3", 2_000).unwrap();

        assert_eq!(fresh_cached_version_at(&path, 1_000), None);
        remove_temporary_update_check(&path);
    }

    #[test]
    fn legacy_marker_is_stale_but_still_counts_for_once_mode() {
        let path = temporary_update_check_path("legacy");
        create_path_if_not_exists(path.parent().unwrap()).unwrap();
        fs::write(&path, "1.2.3").unwrap();

        assert_eq!(fresh_cached_version_at(&path, 1_000), None);
        assert!(has_checked_once(&path));

        let configuration = Some(json!({ "check_updates": "once" }));
        assert!(should_use_local_or_download(&configuration, None, "test", &path).is_err());
        remove_temporary_update_check(&path);
    }

    #[test]
    fn once_mode_ignores_update_check_record_freshness() {
        let path = temporary_update_check_path("once");
        record_successful_update_check_at(&path, "1.2.3", 1_000).unwrap();
        let configuration = Some(json!({ "check_updates": "once" }));

        assert!(should_use_local_or_download(&configuration, None, "test", &path).is_err());
        remove_temporary_update_check(&path);
    }

    #[test]
    fn successful_recheck_refreshes_unchanged_version_timestamp() {
        let path = temporary_update_check_path("refresh");
        record_successful_update_check_at(&path, "1.2.3", 1_000).unwrap();
        record_successful_update_check_at(&path, "1.2.3", 2_000).unwrap();

        let record =
            serde_json::from_slice::<UpdateCheckRecord>(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(record.version, "1.2.3");
        assert_eq!(record.checked_at_unix_seconds, 2_000);
        remove_temporary_update_check(&path);
    }

    #[test]
    fn once_mode_uses_marker_presence_regardless_of_contents() {
        let path = temporary_update_check_path("once-marker-contents");
        create_path_if_not_exists(path.parent().unwrap()).unwrap();

        fs::write(&path, r#"{"version":"1.2.3""#).unwrap();
        assert!(has_checked_once(&path));
        assert_eq!(fresh_cached_version_at(&path, 1_000), None);

        fs::write(&path, "").unwrap();
        assert!(has_checked_once(&path));
        assert_eq!(fresh_cached_version_at(&path, 1_000), None);
        remove_temporary_update_check(&path);
    }

    #[test]
    fn update_check_record_replacement_leaves_no_temporary_file() {
        let path = temporary_update_check_path("atomic");
        record_successful_update_check_at(&path, "1.2.3", 1_000).unwrap();
        record_successful_update_check_at(&path, "1.2.4", 2_000).unwrap();

        let record =
            serde_json::from_slice::<UpdateCheckRecord>(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(record.version, "1.2.4");
        assert_eq!(
            fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1,
            "only the completed update-check record should remain"
        );
        remove_temporary_update_check(&path);
    }

    #[test]
    fn concurrent_update_check_writers_leave_a_valid_record() {
        let path = temporary_update_check_path("concurrent");
        let barrier = Arc::new(Barrier::new(8));
        let writers = (0..8)
            .map(|writer| {
                let path = path.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    record_successful_update_check_at(
                        &path,
                        &format!("1.2.{writer}"),
                        1_000 + writer,
                    )
                })
            })
            .collect::<Vec<_>>();

        for writer in writers {
            writer.join().unwrap().unwrap();
        }

        let record =
            serde_json::from_slice::<UpdateCheckRecord>(&fs::read(&path).unwrap()).unwrap();
        assert!(record.version.starts_with("1.2."));
        assert_eq!(
            fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1,
            "concurrent writers must not leave temporary files"
        );
        remove_temporary_update_check(&path);
    }

    #[test]
    fn native_binary_discovery_ignores_other_extension_versions() {
        let root = temporary_update_check_path("native-binary")
            .parent()
            .unwrap()
            .to_path_buf();
        let old_binary = root.join("v1.0.0").join("test-binary");
        create_path_if_not_exists(old_binary.parent().unwrap()).unwrap();
        fs::write(&old_binary, "").unwrap();

        assert_eq!(find_native_binary_in(&root, "test-binary"), None);

        let current_binary = root.join(extension_release_version()).join("test-binary");
        create_path_if_not_exists(&current_binary).unwrap();
        assert_eq!(
            find_native_binary_in(&root, "test-binary"),
            None,
            "a directory at the binary path must not be accepted"
        );
        fs::remove_dir_all(&current_binary).unwrap();
        create_path_if_not_exists(current_binary.parent().unwrap()).unwrap();
        fs::write(&current_binary, "").unwrap();
        assert_eq!(
            find_native_binary_in(&root, "test-binary"),
            Some(current_binary)
        );

        let development_binary = root.join("test-binary");
        fs::write(&development_binary, "").unwrap();
        assert_eq!(
            find_native_binary_in(&root, "test-binary"),
            Some(development_binary)
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn native_cleanup_removes_old_versions_and_preserves_root_files() {
        let root = temporary_update_check_path("native-cleanup")
            .parent()
            .unwrap()
            .to_path_buf();
        let current_dir = root.join(extension_release_version());
        let old_dir = root.join("v1.0.0");
        let development_binary = root.join("test-binary");
        create_path_if_not_exists(&current_dir).unwrap();
        create_path_if_not_exists(&old_dir).unwrap();
        fs::write(&development_binary, "").unwrap();

        remove_all_directories_except(&root, &extension_release_version()).unwrap();

        assert!(current_dir.is_dir());
        assert!(!old_dir.exists());
        assert!(development_binary.is_file());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn github_token_prefers_github_token() {
        let env = vec![
            ("GH_TOKEN".to_string(), "gh".to_string()),
            ("GITHUB_TOKEN".to_string(), "github".to_string()),
        ];

        assert_eq!(github_token(&env), Some("github"));
    }

    #[test]
    fn github_token_falls_back_to_gh_token() {
        let env = vec![
            ("GITHUB_TOKEN".to_string(), String::new()),
            ("GH_TOKEN".to_string(), "gh".to_string()),
        ];

        assert_eq!(github_token(&env), Some("gh"));
    }

    #[test]
    fn github_token_ignores_missing_and_empty_tokens() {
        let env = vec![("GITHUB_TOKEN".to_string(), String::new())];

        assert_eq!(github_token(&env), None);
    }

    #[test]
    fn test_args_list_with_spaces_quotes_elements() {
        let json = std::fs::read_to_string("testdata/args_with_spaces.json").unwrap();
        let wrapper: ArgsWrapper = serde_json::from_str(&json).unwrap();
        let serialized = serde_json::to_value(&wrapper).unwrap();
        assert_eq!(
            serialized["args"],
            r#""C:\path with spaces\some file.txt" arg2"#
        );
    }

    #[test]
    fn test_args_single_string_preserved_as_is() {
        let json = std::fs::read_to_string("testdata/args_single_string.json").unwrap();
        let wrapper: ArgsWrapper = serde_json::from_str(&json).unwrap();
        let serialized = serde_json::to_value(&wrapper).unwrap();
        assert_eq!(serialized["args"], r#"C:\path with spaces\some file.txt"#);
    }

    #[test]
    fn test_args_list_no_spaces_not_quoted() {
        let json = std::fs::read_to_string("testdata/args_list_no_spaces.json").unwrap();
        let wrapper: ArgsWrapper = serde_json::from_str(&json).unwrap();
        let serialized = serde_json::to_value(&wrapper).unwrap();
        assert_eq!(serialized["args"], "arg1 arg2");
    }

    #[test]
    fn test_args_single_element_with_spaces_quoted() {
        let json =
            std::fs::read_to_string("testdata/args_single_element_with_spaces.json").unwrap();
        let wrapper: ArgsWrapper = serde_json::from_str(&json).unwrap();
        let serialized = serde_json::to_value(&wrapper).unwrap();
        assert_eq!(serialized["args"], r#""path with spaces""#);
    }

    #[test]
    fn test_args_empty_list() {
        let json = std::fs::read_to_string("testdata/args_empty_list.json").unwrap();
        let wrapper: ArgsWrapper = serde_json::from_str(&json).unwrap();
        let serialized = serde_json::to_value(&wrapper).unwrap();
        assert_eq!(serialized["args"], "");
    }

    #[test]
    fn test_file_uri_unix_path() {
        assert_eq!(
            path_to_file_uri("/home/user/project"),
            "file:///home/user/project"
        );
    }

    #[test]
    fn test_file_uri_unix_path_with_spaces() {
        assert_eq!(
            path_to_file_uri("/my/path with/spaces"),
            "file:///my/path%20with/spaces"
        );
    }

    #[test]
    fn test_file_uri_windows_path() {
        assert_eq!(
            path_to_file_uri(r"C:\Users\user\project"),
            "file:///C:/Users/user/project"
        );
    }

    #[test]
    fn test_file_uri_windows_path_with_spaces() {
        assert_eq!(
            path_to_file_uri(r"C:\Users\My User\project"),
            "file:///C:/Users/My%20User/project"
        );
    }

    #[test]
    fn pruning_keeps_hidden_entries() {
        let prefix = test_util::unique_temp_dir("prune-hidden");
        fs::create_dir_all(prefix.join("1.0")).unwrap();
        fs::create_dir_all(prefix.join("2.0")).unwrap();
        fs::create_dir_all(prefix.join(".staging.tmp")).unwrap();
        fs::write(prefix.join(UPDATE_CHECK_MARKER), "x").unwrap();
        fs::write(prefix.join("old.jar"), "x").unwrap();

        remove_all_files_except(&prefix, "2.0").unwrap();

        let mut left: Vec<_> = fs::read_dir(&prefix)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, [".staging.tmp", UPDATE_CHECK_MARKER, "2.0"]);
        let _ = fs::remove_dir_all(prefix);
    }

    #[test]
    fn newest_entry_filters_before_comparing() {
        let prefix = test_util::unique_temp_dir("newest-entry");
        fs::create_dir_all(&prefix).unwrap();
        fs::write(prefix.join("a.jar"), "x").unwrap();
        fs::write(prefix.join("b.txt"), "x").unwrap();
        assert_eq!(newest_entry(&prefix, is_jar), Some(prefix.join("a.jar")));
        assert_eq!(newest_entry(&prefix, Path::is_dir), None);
        let _ = fs::remove_dir_all(prefix);
    }
}
