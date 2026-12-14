//! JetBrains `intellij-server`: IntelliJ IDEA's Java engine exposed over LSP.
//!
//! The server is proprietary and requires an IntelliJ IDEA Ultimate or All
//! Products Pack subscription. It is downloaded directly from JetBrains; the
//! extension never redistributes it.
//!
//! Version discovery mirrors the official VS Code extension
//! (`JetBrains/intellij-server` on Open VSX), whose `server-bundle.json` pins
//! the server build it was released with. Archive names follow a fixed
//! per-platform pattern on `download.jetbrains.com`.

use std::{
    fs,
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};
use zed_extension_api::{
    self as zed, Architecture, DownloadedFileType, LanguageServerId, Os, Worktree,
    current_platform, download_file,
    http_client::{HttpMethod, HttpRequest, fetch},
    make_file_executable,
    serde_json::{self, Value},
};

use crate::{
    config::get_intellij_server_path,
    downloadable::Downloadable,
    util::{create_path_if_not_exists, promote_staged, staging_path, with_download_status},
};

const INSTALL_PATH: &str = "intellij";
/// Directory (inside a version directory) holding the unpacked server.
const SERVER_DIR: &str = "server";
const OPEN_VSX_EXTENSION: &str = "JetBrains/intellij-server";
const DOWNLOAD_BASE: &str = "https://download.jetbrains.com/language-server/intellij-server";
/// Number of hex characters of the EULA's SHA-256 the server expects in `--eula`.
const EULA_HASH_LEN: usize = 16;

pub struct Intellij;

impl Downloadable for Intellij {
    const INSTALL_PATH: &'static str = INSTALL_PATH;

    fn find_local(&self) -> Option<PathBuf> {
        find_latest_installation(Path::new(INSTALL_PATH), current_platform().0)
    }

    fn fetch_latest_version(&self, _worktree: &Worktree) -> zed::Result<String> {
        let (target, ..) = platform_artifacts(current_platform())?;
        let metadata: Value = get_json(&format!(
            "https://open-vsx.org/api/{OPEN_VSX_EXTENSION}/{target}/latest"
        ))
        .map_err(|err| format!("Failed to query Open VSX for {OPEN_VSX_EXTENSION}: {err}"))?;
        let extension_version = metadata
            .get("version")
            .and_then(Value::as_str)
            .ok_or("Open VSX response did not contain an extension version")?;

        // `server-bundle.json` is the only place the server build is published.
        // The unpkg endpoint serves it without downloading the ~50 MB VSIX; it
        // ignores the target platform, but the server version is shared by all
        // platforms, so only `version` is read from it.
        let bundle: Value = get_json(&format!(
            "https://open-vsx.org/vscode/unpkg/{OPEN_VSX_EXTENSION}/{extension_version}/extension/server-bundle.json"
        ))
        .map_err(|err| format!("Failed to read IntelliJ server bundle metadata: {err}"))?;
        bundle
            .get("version")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "IntelliJ server bundle metadata did not contain a version".to_string())
    }

    fn download(
        &mut self,
        version: &str,
        language_server_id: &LanguageServerId,
        _worktree: &Worktree,
    ) -> zed::Result<PathBuf> {
        let version_dir = PathBuf::from(INSTALL_PATH).join(version);
        let server_dir = version_dir.join(SERVER_DIR);
        let os = current_platform().0;

        let is_complete = |root: &Path| launcher_path(root, os).is_file();
        if is_complete(&server_dir) {
            return Ok(server_dir);
        }

        let (_, suffix, file_type) = platform_artifacts(current_platform())?;
        let url = format!("{DOWNLOAD_BASE}/{version}/intellij-server-{version}{suffix}");
        let staging = staging_path(Path::new(INSTALL_PATH), version)?;
        let installed = with_download_status(language_server_id, || {
            create_path_if_not_exists(&version_dir)
                .map_err(|err| format!("Failed to create IntelliJ server directory: {err}"))?;
            download_file(&url, &staging.to_string_lossy(), file_type)
                .map_err(|err| format!("Failed to download IntelliJ server from {url}: {err}"))?;

            // Archives wrap the server in a single top-level directory
            // (e.g. `intellij-server-2027.1/`); promote it to a stable name.
            let root = find_server_root(&staging, os)
                .ok_or("Downloaded IntelliJ server archive did not contain bin/intellij-server")?;
            // Fix permissions before the install becomes visible as `server/`,
            // so an interrupted pass is retried by the next download instead
            // of leaving a half-executable install that `find_local` accepts.
            if os != Os::Windows {
                restore_executable_bits(&root)?;
            }
            promote_staged(&root, &server_dir, is_complete, "IntelliJ server")
        });
        let _ = fs::remove_dir_all(&staging);
        installed?;

        prune_old_versions(Path::new(INSTALL_PATH), version, os);
        Ok(server_dir)
    }

    fn user_configured_path(
        &self,
        configuration: &Option<Value>,
        worktree: &Worktree,
    ) -> Option<String> {
        get_intellij_server_path(configuration, worktree)
    }
}

/// Path of the server launcher inside a server root.
pub fn launcher_path(server_root: &Path, os: Os) -> PathBuf {
    let launcher = match os {
        Os::Windows => "intellij-server.exe",
        _ => "intellij-server",
    };
    server_root.join("bin").join(launcher)
}

/// The `--eula` argument: the leading hex digits of the SHA-256 of the
/// server's bundled `EULA.txt`. Passing it records that the user accepted the
/// exact agreement text shipped with this server build.
pub fn eula_hash(server_root: &Path) -> zed::Result<String> {
    let eula_path = server_root.join("EULA.txt");
    let eula = fs::read(&eula_path)
        .map_err(|err| format!("Failed to read {}: {err}", eula_path.display()))?;
    Ok(hash_prefix(&eula))
}

fn hash_prefix(bytes: &[u8]) -> String {
    let digest = hex::encode(Sha256::digest(bytes));
    digest[..EULA_HASH_LEN].to_string()
}

fn get_json(url: &str) -> zed::Result<Value> {
    let response = fetch(
        &HttpRequest::builder()
            .method(HttpMethod::Get)
            .url(url)
            .build()?,
    )?;
    serde_json::from_slice(&response.body)
        .map_err(|err| format!("Malformed JSON from {url}: {err}"))
}

/// Open VSX target, archive suffix and archive format published for each
/// platform. The macOS `.sit` archives are plain zip files.
fn platform_artifacts(
    platform: (Os, Architecture),
) -> zed::Result<(&'static str, &'static str, DownloadedFileType)> {
    use DownloadedFileType::{GzipTar, Zip};
    Ok(match platform {
        (Os::Mac, Architecture::Aarch64) => ("darwin-arm64", "-aarch64.sit", Zip),
        (Os::Mac, Architecture::X8664) => ("darwin-x64", ".sit", Zip),
        (Os::Linux, Architecture::Aarch64) => ("linux-arm64", "-aarch64.tar.gz", GzipTar),
        (Os::Linux, Architecture::X8664) => ("linux-x64", ".tar.gz", GzipTar),
        (Os::Windows, Architecture::Aarch64) => ("win32-arm64", "-aarch64.win.zip", Zip),
        (Os::Windows, Architecture::X8664) => ("win32-x64", ".win.zip", Zip),
        (os, arch) => {
            return Err(format!(
                "The IntelliJ language server is not available for {os:?} {arch:?}"
            ));
        }
    })
}

/// Locate the server root: the extraction directory itself, or its single
/// top-level child, whichever contains the launcher.
fn find_server_root(extract_dir: &Path, os: Os) -> Option<PathBuf> {
    if launcher_path(extract_dir, os).is_file() {
        return Some(extract_dir.to_path_buf());
    }
    fs::read_dir(extract_dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.is_dir() && launcher_path(path, os).is_file())
}

/// Version directories under `install_path` (dot-files excluded), oldest
/// first, with whether each holds a complete install.
fn installed_versions(install_path: &Path, os: Os) -> Vec<(Vec<u64>, String, bool)> {
    let Ok(entries) = fs::read_dir(install_path) else {
        return Vec::new();
    };
    let mut versions: Vec<_> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.'))
        .map(|name| {
            let complete = launcher_path(&install_path.join(&name).join(SERVER_DIR), os).is_file();
            (version_key(&name), name, complete)
        })
        .collect();
    versions.sort();
    versions
}

/// Newest complete installation under `install_path`, by version directory.
fn find_latest_installation(install_path: &Path, os: Os) -> Option<PathBuf> {
    installed_versions(install_path, os)
        .into_iter()
        .rfind(|(.., complete)| *complete)
        .map(|(_, name, _)| install_path.join(name).join(SERVER_DIR))
}

/// Delete installs other than the current and the previous one. The previous
/// version is kept because a server started from it in another window may
/// still be running and loading files from it (plugin jars, the JBR's
/// `jspawnhelper`); it is pruned once a newer version supersedes it. Only a
/// complete install counts as the previous version, so a directory left by a
/// failed download never takes its place. Dot-files (update-check markers)
/// are never touched.
fn prune_old_versions(install_path: &Path, current: &str, os: Os) {
    let mut versions = installed_versions(install_path, os);
    versions.retain(|(_, name, _)| name != current);
    if let Some(previous) = versions.iter().rposition(|(.., complete)| *complete) {
        versions.remove(previous);
    }
    for (_, name, _) in versions {
        if let Err(err) = fs::remove_dir_all(install_path.join(&name)) {
            println!("Failed to remove old IntelliJ server {name}: {err}");
        }
    }
}

fn version_key(version: &str) -> Vec<u64> {
    version
        .split('.')
        .map(|part| part.parse().unwrap_or(0))
        .collect()
}

/// Zip extraction does not reliably preserve Unix permissions, and the server
/// launches several native helpers (the launcher, the bundled JBR's `java`,
/// `jspawnhelper`, pty4j's spawn helper). Re-apply the executable bit to every
/// file in a `bin/` directory and to the known helpers.
fn restore_executable_bits(server_dir: &Path) -> zed::Result<()> {
    let mut pending = vec![server_dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let in_bin = dir.file_name().is_some_and(|name| name == "bin");
        for entry in entries.filter_map(Result::ok) {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if file_type.is_dir() {
                pending.push(path);
            } else if file_type.is_file() && (in_bin || is_native_helper(&path)) {
                make_file_executable(&path.to_string_lossy()).map_err(|err| {
                    format!("Failed to make {} executable: {err}", path.display())
                })?;
            }
        }
    }
    Ok(())
}

fn is_native_helper(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == "jspawnhelper" || name.ends_with("spawn-helper"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        crate::util::test_util::unique_temp_dir(&format!("intellij-{label}"))
    }

    fn make_server(root: &Path) {
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(launcher_path(root, Os::Linux), b"").unwrap();
    }

    #[test]
    fn archive_suffixes_match_jetbrains_naming() {
        let cases = [
            ((Os::Mac, Architecture::Aarch64), "-aarch64.sit"),
            ((Os::Mac, Architecture::X8664), ".sit"),
            ((Os::Linux, Architecture::Aarch64), "-aarch64.tar.gz"),
            ((Os::Linux, Architecture::X8664), ".tar.gz"),
            ((Os::Windows, Architecture::Aarch64), "-aarch64.win.zip"),
            ((Os::Windows, Architecture::X8664), ".win.zip"),
        ];
        for (platform, suffix) in cases {
            assert_eq!(platform_artifacts(platform).unwrap().1, suffix);
        }
        assert!(platform_artifacts((Os::Linux, Architecture::X86)).is_err());
    }

    #[test]
    fn eula_hash_is_sha256_prefix() {
        // sha256("abc") = ba7816bf8f01cfea414140de5dae2223...
        assert_eq!(hash_prefix(b"abc"), "ba7816bf8f01cfea");
    }

    #[test]
    fn server_root_is_promoted_from_single_child() {
        let extract = temp_dir("root");
        let nested = extract.join("intellij-server-2027.1");
        make_server(&nested);
        assert_eq!(find_server_root(&extract, Os::Linux), Some(nested));
        fs::remove_dir_all(extract).unwrap();
    }

    #[test]
    fn server_root_accepts_flat_archive() {
        let extract = temp_dir("flat");
        make_server(&extract);
        assert_eq!(find_server_root(&extract, Os::Linux), Some(extract.clone()));
        fs::remove_dir_all(extract).unwrap();
    }

    #[test]
    fn pruning_keeps_current_and_previous_versions() {
        let install = temp_dir("prune");
        for version in ["271.1.0", "271.2.0", "271.10.0", "272.1.0"] {
            make_server(&install.join(version).join(SERVER_DIR));
        }
        // Left by a failed download: newer, but not a usable previous version.
        fs::create_dir_all(install.join("271.20.0")).unwrap();
        fs::write(install.join(".update_checked"), "x").unwrap();
        prune_old_versions(&install, "272.1.0", Os::Linux);
        let mut left: Vec<_> = fs::read_dir(&install)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, [".update_checked", "271.10.0", "272.1.0"]);
        fs::remove_dir_all(install).unwrap();
    }

    #[test]
    fn latest_installation_compares_numerically() {
        let install = temp_dir("install");
        make_server(&install.join("271.999.0").join(SERVER_DIR));
        make_server(&install.join("271.3588.0").join(SERVER_DIR));
        // Incomplete install (no launcher) is ignored.
        fs::create_dir_all(install.join("272.1.0").join(SERVER_DIR)).unwrap();
        assert_eq!(
            find_latest_installation(&install, Os::Linux),
            Some(install.join("271.3588.0").join(SERVER_DIR))
        );
        fs::remove_dir_all(install).unwrap();
    }
}
