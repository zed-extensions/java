//! JetBrains `intellij-server`: IntelliJ IDEA's Java engine exposed over LSP.
//!
//! The server is proprietary and requires an IntelliJ IDEA Ultimate or All
//! Products Pack subscription. It is downloaded directly from JetBrains; the
//! extension never redistributes it.
//!
//! Version discovery follows stable releases of the official VS Code extension
//! (`JetBrains/intellij-server` on Open VSX), whose `server-bundle.json` pins
//! the server build it was released with. Archive names follow a fixed
//! per-platform pattern on `download.jetbrains.com`.

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use zed_extension_api::{
    self as zed, Architecture, DownloadedFileType, LanguageServerId, Os, Worktree,
    current_platform, download_file,
    http_client::{HttpMethod, HttpRequest, fetch},
    make_file_executable,
    serde_json::{self, Value},
};

use crate::{
    downloadable::Downloadable,
    util::{create_path_if_not_exists, promote_staged, staging_path, with_download_status},
};

const INSTALL_PATH: &str = "intellij";
const STABLE_RELEASE_MARKER: &str = ".stable-release";
/// Directory (inside a version directory) holding the unpacked server.
const SERVER_DIR: &str = "server";
const OPEN_VSX_EXTENSION: &str = "JetBrains/intellij-server";
const DOWNLOAD_BASE: &str = "https://download.jetbrains.com/language-server/intellij-server";

pub struct Intellij;

impl Downloadable for Intellij {
    const INSTALL_PATH: &'static str = INSTALL_PATH;

    fn find_local(&self) -> Option<PathBuf> {
        find_latest_installation(Path::new(INSTALL_PATH), current_platform().0)
    }

    fn update_check_path(&self) -> PathBuf {
        // Older clients write .update_checked for releases from either channel.
        Path::new(INSTALL_PATH).join(".stable_update_checked")
    }

    fn fetch_latest_version(&self, _worktree: &Worktree) -> zed::Result<String> {
        let (target, ..) = platform_artifacts(current_platform())?;
        stable_server_version(target, get_json)
    }

    fn download(
        &mut self,
        version: &str,
        language_server_id: &LanguageServerId,
        _worktree: &Worktree,
    ) -> zed::Result<PathBuf> {
        if !is_numeric_version(version) {
            return Err(format!("Invalid IntelliJ server build number: {version}"));
        }
        let version_dir = PathBuf::from(INSTALL_PATH).join(version);
        let server_dir = version_dir.join(SERVER_DIR);
        let os = current_platform().0;

        let is_complete = |root: &Path| launcher_path(root, os).is_file();
        if is_complete(&server_dir) {
            // A matching build from an older installer can be reused in place.
            record_stable_release(&version_dir)?;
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

        record_stable_release(&version_dir)?;
        prune_old_versions(Path::new(INSTALL_PATH), version, os);
        Ok(server_dir)
    }
}

fn record_stable_release(version_dir: &Path) -> zed::Result<()> {
    let marker = version_dir.join(STABLE_RELEASE_MARKER);
    if !marker.is_file() {
        fs::write(&marker, [])
            .map_err(|err| format!("Failed to record stable release at {marker:?}: {err}"))?;
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReleasePage {
    extensions: Vec<ExtensionRelease>,
    offset: usize,
    total_size: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExtensionRelease {
    version: String,
    target_platform: String,
    pre_release: Option<bool>,
}

fn stable_server_version(
    target: &str,
    mut fetch_json: impl FnMut(&str) -> zed::Result<Value>,
) -> zed::Result<String> {
    // Open VSX orders versions newest first. Its "latest" alias includes prereleases.
    let mut offset = 0;
    let extension_version = loop {
        let url = format!(
            "https://open-vsx.org/api/v2/-/query?extensionId=JetBrains.intellij-server&targetPlatform={target}&includeAllVersions=true&size=50&offset={offset}"
        );
        let metadata = fetch_json(&url)
            .map_err(|err| format!("Failed to query Open VSX for {OPEN_VSX_EXTENSION}: {err}"))?;
        let page: ReleasePage = serde_json::from_value(metadata)
            .map_err(|err| format!("Invalid Open VSX release list: {err}"))?;
        if page.offset != offset {
            return Err(format!(
                "Unexpected Open VSX release list offset: {}",
                page.offset
            ));
        }
        if let Some(release) = page.extensions.iter().find(|release| {
            release.pre_release == Some(false)
                && release.target_platform == target
                && is_numeric_version(&release.version)
        }) {
            break release.version.clone();
        }
        offset += page.extensions.len();
        if page.extensions.is_empty() || offset >= page.total_size {
            return Err(format!(
                "No stable {OPEN_VSX_EXTENSION} release found for {target}"
            ));
        }
    };

    let bundle = fetch_json(&format!(
        "https://open-vsx.org/vscode/unpkg/{OPEN_VSX_EXTENSION}/{extension_version}/extension/server-bundle.json?target={target}"
    ))
    .map_err(|err| format!("Failed to read IntelliJ server bundle metadata: {err}"))?;
    bundle["version"]
        .as_str()
        .filter(|version| is_numeric_version(version))
        .map(str::to_owned)
        .ok_or_else(|| {
            "IntelliJ server bundle metadata did not contain a numeric build number".into()
        })
}

fn is_numeric_version(version: &str) -> bool {
    version
        .split('.')
        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Path of the server launcher inside a server root.
pub fn launcher_path(server_root: &Path, os: Os) -> PathBuf {
    let launcher = match os {
        Os::Windows => "intellij-server.exe",
        _ => "intellij-server",
    };
    server_root.join("bin").join(launcher)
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

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum InstallState {
    Incomplete,
    Unconfirmed,
    Stable,
}

/// Numeric version directories under `install_path`, oldest first.
fn installed_versions(install_path: &Path, os: Os) -> Vec<(Vec<u64>, String, InstallState)> {
    let Ok(entries) = fs::read_dir(install_path) else {
        return Vec::new();
    };
    let mut versions: Vec<_> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_numeric_version(name))
        .map(|name| {
            let dir = install_path.join(&name);
            let state = if !launcher_path(&dir.join(SERVER_DIR), os).is_file() {
                InstallState::Incomplete
            } else if dir.join(STABLE_RELEASE_MARKER).is_file() {
                InstallState::Stable
            } else {
                InstallState::Unconfirmed
            };
            (version_key(&name), name, state)
        })
        .collect();
    versions.sort();
    versions
}

/// Newest complete installation confirmed by a stable release manifest.
fn find_latest_installation(install_path: &Path, os: Os) -> Option<PathBuf> {
    installed_versions(install_path, os)
        .into_iter()
        .rfind(|(.., state)| *state == InstallState::Stable)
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
    // On the first stable install, the previous running server can still be unmarked.
    let previous = versions
        .iter()
        .rposition(|(.., state)| *state == InstallState::Stable)
        .or_else(|| {
            versions
                .iter()
                .rposition(|(.., state)| *state == InstallState::Unconfirmed)
        });
    if let Some(previous) = previous {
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
    use serde_json::json;

    fn temp_dir(label: &str) -> PathBuf {
        crate::util::test_util::unique_temp_dir(&format!("intellij-{label}"))
    }

    fn make_server(root: &Path) {
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(launcher_path(root, Os::Linux), b"").unwrap();
    }

    #[test]
    fn resolves_the_first_stable_release_for_the_target_across_pages() {
        let mut urls = Vec::new();
        let build = stable_server_version("darwin-arm64", |url| {
            urls.push(url.to_owned());
            Ok(match urls.len() {
                1 => json!({"offset": 0, "totalSize": 6, "extensions": [
                    {"version": "1.0.260", "targetPlatform": "darwin-arm64", "preRelease": true},
                    {"version": "1.0.259", "targetPlatform": "darwin-arm64"},
                    {"version": "1.0.258", "targetPlatform": "linux-x64", "preRelease": false},
                    {"version": "1.0.250-rc.1", "targetPlatform": "darwin-arm64", "preRelease": false}
                ]}),
                2 => json!({"offset": 4, "totalSize": 6, "extensions": [
                    {"version": "1.0.245", "targetPlatform": "darwin-arm64", "preRelease": false},
                    {"version": "1.0.162", "targetPlatform": "darwin-arm64", "preRelease": false}
                ]}),
                3 => json!({"version": "271.4960.0"}),
                _ => panic!("unexpected request: {url}"),
            })
        }).unwrap();
        assert_eq!(build, "271.4960.0");
        assert!(urls[0].contains("extensionId=JetBrains.intellij-server&targetPlatform=darwin-arm64&includeAllVersions=true"));
        assert!(urls[0].ends_with("&offset=0"));
        assert!(urls[1].ends_with("&offset=4"));
        assert_eq!(
            urls[2],
            "https://open-vsx.org/vscode/unpkg/JetBrains/intellij-server/1.0.245/extension/server-bundle.json?target=darwin-arm64"
        );
    }

    #[test]
    fn no_stable_release_is_an_error_before_fetching_the_bundle() {
        let err = stable_server_version("linux-x64", |url| {
            assert!(url.contains("/query?"));
            Ok(json!({"offset": 0, "totalSize": 1, "extensions": [
                {"version": "1.0.260", "targetPlatform": "linux-x64", "preRelease": true}
            ]}))
        })
        .unwrap_err();
        assert!(err.contains("No stable") && err.contains("linux-x64"));
    }

    #[test]
    fn legacy_cache_is_reused_only_after_stable_release_confirmation() {
        use crate::util::{
            fresh_cached_version, record_successful_update_check, update_check_path,
        };

        let work = temp_dir("stable-cache");
        let install = work.join("intellij");
        assert_eq!(work.join(Intellij::INSTALL_PATH), install);
        let old_preview = "271.5828.0";
        let stable = "271.4960.0";
        make_server(&install.join(old_preview).join(SERVER_DIR));
        make_server(&install.join(stable).join(SERVER_DIR));
        record_successful_update_check(&work.join(update_check_path("intellij")), old_preview)
            .unwrap();
        let marker = work.join(Intellij.update_check_path());
        assert!(fresh_cached_version(&marker).is_none());
        assert!(find_latest_installation(&install, Os::Linux).is_none());

        record_stable_release(&install.join(stable)).unwrap();
        record_successful_update_check(&marker, stable).unwrap();
        assert_eq!(fresh_cached_version(&marker).as_deref(), Some(stable));
        assert_eq!(
            find_latest_installation(&install, Os::Linux),
            Some(install.join(stable).join(SERVER_DIR))
        );
        fs::remove_dir_all(work).unwrap();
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

        // Once there is a confirmed previous release, retain it ahead of a
        // numerically newer preview left over from the old installer.
        record_stable_release(&install.join("271.10.0")).unwrap();
        make_server(&install.join("273.1.0").join(SERVER_DIR));
        prune_old_versions(&install, "272.1.0", Os::Linux);
        assert!(install.join("271.10.0").exists());
        assert!(!install.join("273.1.0").exists());
        fs::remove_dir_all(install).unwrap();
    }

    #[test]
    fn latest_installation_compares_numerically() {
        let install = temp_dir("install");
        for version in ["271.999.0", "271.3588.0"] {
            make_server(&install.join(version).join(SERVER_DIR));
            record_stable_release(&install.join(version)).unwrap();
        }
        // Incomplete install (no launcher) is ignored.
        fs::create_dir_all(install.join("272.1.0").join(SERVER_DIR)).unwrap();
        record_stable_release(&install.join("272.1.0")).unwrap();
        assert_eq!(
            find_latest_installation(&install, Os::Linux),
            Some(install.join("271.3588.0").join(SERVER_DIR))
        );
        fs::remove_dir_all(install).unwrap();
    }
}
