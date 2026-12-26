use std::{
    env::current_dir,
    fs::{self, read_dir},
    path::{Path, PathBuf},
};

use zed_extension_api::{
    self as zed, Architecture, DownloadedFileType, LanguageServerId, Os, Worktree,
    current_platform, download_file,
    http_client::{HttpMethod, HttpRequest, fetch},
    make_file_executable,
    serde_json::Value,
};

use crate::{
    config::{get_jdtls_data_directory, is_java_autodownload, jdtls_string_setting},
    downloadable::Downloadable,
    jdk::Jdk,
    util::{
        download_jar, get_curr_dir, get_java_exec_name, get_java_executable,
        get_java_major_version, get_latest_versions_from_tag, is_jar, newest_entry, path_to_string,
        promote_staged, remove_all_directories_except, remove_all_files_except, shell_env_var,
        staging_path, with_download_status,
    },
};

const JDTLS_INSTALL_PATH: &str = "jdtls";
const JDTLS_REPO: &str = "eclipse-jdtls/eclipse.jdt.ls";
const LOMBOK_INSTALL_PATH: &str = "lombok";
const LOMBOK_REPO: &str = "projectlombok/lombok";

const JAVA_VERSION_ERROR: &str = "Current JDTLS versions require at least Java version 25 to run. You can either specify a different JDK to use by configuring lsp.jdtls.settings.java_home to point to a different JDK, or set lsp.jdtls.settings.jdk_auto_download to true to let the extension automatically download one for you.";
// --- Jdtls Component ---

pub struct Jdtls;

impl Downloadable for Jdtls {
    const INSTALL_PATH: &'static str = JDTLS_INSTALL_PATH;

    fn find_local(&self) -> Option<PathBuf> {
        let (binary_name, config_directory) =
            (get_binary_name(), get_shared_config_directory_name());
        newest_entry(Path::new(JDTLS_INSTALL_PATH), |path| {
            path.is_dir() && is_complete_jdtls_install(path, binary_name, config_directory)
        })
    }

    fn fetch_latest_version(&self, worktree: &Worktree) -> zed::Result<String> {
        let (last, _) = get_latest_versions_from_tag(JDTLS_REPO, worktree)
            .map_err(|err| format!("Failed to fetch JDTLS versions from {JDTLS_REPO}: {err}"))?;
        Ok(last)
    }

    fn download(
        &mut self,
        version: &str,
        language_server_id: &LanguageServerId,
        _worktree: &Worktree,
    ) -> zed::Result<PathBuf> {
        let prefix = PathBuf::from(JDTLS_INSTALL_PATH);
        let binary_name = get_binary_name();
        let config_directory = get_shared_config_directory_name();
        if let Some(build_path) =
            installed_jdtls_version(&prefix, version, binary_name, config_directory)
        {
            return Ok(build_path);
        }

        let build_path = prefix.join(version);
        let latest_version_build = download_jdtls_milestone(version)?.trim_end().to_string();

        let download_url = format!(
            "https://www.eclipse.org/downloads/download.php?file=/jdtls/milestones/{version}/{latest_version_build}"
        );
        let staging_path = staging_path(&prefix, version)?;
        let staging_binary_path = jdtls_binary_path(&staging_path, binary_name);
        let staged = with_download_status(language_server_id, || {
            download_file(
                &download_url,
                path_to_string(staging_path.clone())
                    .map_err(|err| format!("Invalid JDTLS staging path {staging_path:?}: {err}"))?
                    .as_str(),
                DownloadedFileType::GzipTar,
            )
            .map_err(|err| format!("Failed to download JDTLS from {download_url}: {err}"))?;
            make_file_executable(
                path_to_string(&staging_binary_path)
                    .map_err(|err| {
                        format!("Invalid JDTLS binary path {staging_binary_path:?}: {err}")
                    })?
                    .as_str(),
            )
            .map_err(|err| {
                format!("Failed to make JDTLS executable at {staging_binary_path:?}: {err}")
            })?;

            promote_staged(
                &staging_path,
                &build_path,
                |path| is_complete_jdtls_install(path, binary_name, config_directory),
                "JDTLS",
            )
        });
        if let Err(err) = staged {
            let _ = fs::remove_dir_all(&staging_path);
            return Err(err);
        }

        let _ = remove_all_directories_except(&prefix, version);
        Ok(build_path)
    }
}

// --- Lombok Component ---

pub struct Lombok;

impl Downloadable for Lombok {
    const INSTALL_PATH: &'static str = LOMBOK_INSTALL_PATH;

    fn find_local(&self) -> Option<PathBuf> {
        newest_entry(&get_curr_dir().ok()?.join(LOMBOK_INSTALL_PATH), is_jar)
    }

    fn fetch_latest_version(&self, worktree: &Worktree) -> zed::Result<String> {
        let (latest_version, _) = get_latest_versions_from_tag(LOMBOK_REPO, worktree)
            .map_err(|err| format!("Failed to fetch Lombok versions from {LOMBOK_REPO}: {err}"))?;
        Ok(latest_version)
    }

    fn download(
        &mut self,
        version: &str,
        language_server_id: &LanguageServerId,
        _worktree: &Worktree,
    ) -> zed::Result<PathBuf> {
        let prefix = get_curr_dir()
            .map_err(|err| format!("Failed to get extension directory for Lombok: {err}"))?
            .join(LOMBOK_INSTALL_PATH);
        let jar_name = format!("lombok-{version}.jar");
        let jar_path = download_jar(
            language_server_id,
            &prefix,
            &jar_name,
            &format!("https://projectlombok.org/downloads/{jar_name}"),
        )?;
        let _ = remove_all_files_except(&prefix, &jar_name);
        Ok(jar_path)
    }
}

// --- JDTLS launch utilities ---

/// Parse a JVM memory string (e.g. "2G", "512m", "1024k") into bytes.
fn parse_memory_value(s: &str) -> Option<u64> {
    let (num, multiplier) = match s.as_bytes().last()? {
        b't' | b'T' => (&s[..s.len() - 1], 1_u64 << 40),
        b'g' | b'G' => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        b'm' | b'M' => (&s[..s.len() - 1], 1024 * 1024),
        b'k' | b'K' => (&s[..s.len() - 1], 1024),
        _ => (s, 1),
    };
    let (digits, radix) = match num.strip_prefix("0x").or_else(|| num.strip_prefix("0X")) {
        Some(hex) => (hex, 16),
        None => (num, 10),
    };
    if digits.starts_with('+') {
        return None;
    }
    u64::from_str_radix(digits, radix)
        .ok()?
        .checked_mul(multiplier)
}

pub fn jdtls_heap_args(configuration: &Option<Value>) -> zed::Result<Vec<String>> {
    let size = |key| -> zed::Result<Option<(&str, u64)>> {
        jdtls_string_setting(configuration, key)?
            .map(|value| {
                parse_memory_value(value)
                    .map(|bytes| (value, bytes))
                    .ok_or_else(|| format!("Invalid JDTLS {key} heap size: {value}"))
            })
            .transpose()
    };
    let mut min = size("min_memory")?.unwrap_or(("1G", 1 << 30));
    let mut max = size("max_memory")?;
    if let Some(max) = &mut max
        && min.1 > max.1
    {
        std::mem::swap(&mut min, max);
    }
    let mut args = vec![format!("-Xms{}", min.0)];
    if let Some((max, _)) = max {
        args.push(format!("-Xmx{max}"));
    }
    Ok(args)
}

pub fn jdtls_java_executable(
    configuration: &Option<Value>,
    worktree: &Worktree,
    language_server_id: &LanguageServerId,
    jdk: &mut Jdk,
) -> zed::Result<String> {
    let mut java_executable = get_java_executable(configuration, worktree, language_server_id)
        .map_err(|err| format!("Failed to locate Java executable for JDTLS: {err}"))?;
    let mut java_major_version = get_java_major_version(&java_executable)
        .map_err(|err| format!("Failed to determine Java version: {err}"))?;
    if java_major_version < 25 {
        if is_java_autodownload(configuration) {
            java_executable = jdk
                .get_bin_path(language_server_id, configuration, worktree)
                .map_err(|err| format!("Failed to auto-download JDK for JDTLS: {err}"))?
                .join(get_java_exec_name());
            java_major_version = get_java_major_version(&java_executable).map_err(|err| {
                format!("Failed to determine auto-downloaded Java version: {err}")
            })?;
            if java_major_version < 25 {
                return Err(JAVA_VERSION_ERROR.to_string());
            }
        } else {
            return Err(JAVA_VERSION_ERROR.to_string());
        }
    }

    path_to_string(java_executable)
}

pub fn build_jdtls_launch_args(
    jdtls_path: &Path,
    jdtls_data_path: String,
    java_executable: String,
    jvm_args: Vec<String>,
) -> zed::Result<Vec<String>> {
    let extension_workdir = get_curr_dir()
        .map_err(|err| format!("Failed to get extension working directory: {err}"))?;

    let jdtls_base_path = extension_workdir.join(jdtls_path);

    let shared_config_path = get_shared_config_path(&jdtls_base_path);
    let jar_path = find_equinox_launcher(&jdtls_base_path).map_err(|err| {
        format!("Failed to find JDTLS equinox launcher in {jdtls_base_path:?}: {err}")
    })?;

    let mut args = vec![
        java_executable,
        "-Declipse.application=org.eclipse.jdt.ls.core.id1".to_string(),
        "-Dosgi.bundles.defaultStartLevel=4".to_string(),
        "-Declipse.product=org.eclipse.jdt.ls.core.product".to_string(),
        "-Dosgi.checkConfiguration=true".to_string(),
        format!(
            "-Dosgi.sharedConfiguration.area={}",
            path_to_string(shared_config_path)?
        ),
        "-Dosgi.sharedConfiguration.area.readOnly=true".to_string(),
        "-Dosgi.configuration.cascaded=true".to_string(),
        "-Djava.import.generatesMetadataFilesAtProjectRoot=false".to_string(),
        "-Djava.net.preferIPv4Stack=true".to_string(),
    ];
    args.extend(vec![
        "--add-modules=ALL-SYSTEM".to_string(),
        "--add-opens".to_string(),
        "java.base/java.util=ALL-UNNAMED".to_string(),
        "--add-opens".to_string(),
        "java.base/java.lang=ALL-UNNAMED".to_string(),
    ]);
    args.extend(jvm_args);
    args.extend(vec![
        "-jar".to_string(),
        path_to_string(jar_path)?,
        "-nosplash".to_string(),
    ]);
    append_jdtls_data_args(&mut args, jdtls_data_path);
    args.push("-Djdk.xml.maxGeneralEntitySizeLimit=0".to_string());
    args.push("-Djdk.xml.totalEntitySizeLimit=0".to_string());
    Ok(args)
}

pub fn get_jdtls_launcher_from_path(worktree: &Worktree) -> Option<String> {
    worktree.which(get_binary_name())
}

fn download_jdtls_milestone(version: &str) -> zed::Result<String> {
    String::from_utf8(
        fetch(
            &HttpRequest::builder()
                .method(HttpMethod::Get)
                .url(format!(
                    "https://download.eclipse.org/jdtls/milestones/{version}/latest.txt"
                ))
                .build()?,
        )
        .map_err(|err| format!("Failed to get latest version's build: {err}"))?
        .body,
    )
    .map_err(|err| format!("Failed to get latest version's build (malformed response): {err}"))
}

/// Return the launcher path expected inside an extracted JDTLS installation.
fn jdtls_binary_path(install_path: &Path, binary_name: &str) -> PathBuf {
    install_path.join("bin").join(binary_name)
}

/// Return the tag-specific installation path only when all required JDTLS files are present.
fn installed_jdtls_version(
    prefix: &Path,
    version: &str,
    binary_name: &str,
    config_directory: &str,
) -> Option<PathBuf> {
    let install_path = prefix.join(version);
    is_complete_jdtls_install(&install_path, binary_name, config_directory).then_some(install_path)
}

/// Validate the launcher, platform configuration, and Equinox launcher needed to start JDTLS.
fn is_complete_jdtls_install(
    install_path: &Path,
    binary_name: &str,
    config_directory: &str,
) -> bool {
    jdtls_binary_path(install_path, binary_name).is_file()
        && install_path.join(config_directory).is_dir()
        && find_equinox_launcher(install_path).is_ok()
}

fn find_equinox_launcher(jdtls_base_directory: &Path) -> Result<PathBuf, String> {
    let plugins_dir = jdtls_base_directory.join("plugins");

    let specific_launcher = plugins_dir.join("org.eclipse.equinox.launcher.jar");
    if specific_launcher.is_file() {
        return Ok(specific_launcher);
    }

    let entries =
        read_dir(&plugins_dir).map_err(|err| format!("Failed to read plugins directory: {err}"))?;

    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.is_file()
                && path.file_name().and_then(|s| s.to_str()).is_some_and(|s| {
                    s.starts_with("org.eclipse.equinox.launcher_") && s.ends_with(".jar")
                })
        })
        .ok_or_else(|| "Cannot find equinox launcher".to_string())
}

pub fn get_configured_jdtls_data_path(
    configuration: &Option<Value>,
    worktree: &Worktree,
) -> zed::Result<Option<PathBuf>> {
    let base_directory = get_jdtls_data_directory(configuration, worktree)?;
    Ok(base_directory.map(|base_directory| {
        build_jdtls_data_path(Path::new(&base_directory), &worktree.root_path())
    }))
}

pub fn append_jdtls_data_args(args: &mut Vec<String>, path: String) {
    args.extend(["-data".to_string(), path]);
}

pub fn get_default_jdtls_data_path(worktree: &Worktree) -> zed::Result<PathBuf> {
    let base_cachedir = default_cache_base_dir(worktree)?;
    Ok(build_jdtls_data_path(
        &base_cachedir.join("jdtls"),
        &worktree.root_path(),
    ))
}

/// Platform cache directory used for per-worktree language server data
/// (`$XDG_CACHE_HOME`, `~/Library/Caches`, `~/.cache` or `%APPDATA%`), falling
/// back to `caches/` in the extension work directory.
pub fn default_cache_base_dir(worktree: &Worktree) -> zed::Result<PathBuf> {
    let env = worktree.shell_env();
    let var = |key: &str| shell_env_var(&env, key).map(PathBuf::from);
    let home_cache = |subdir: &Path| var("HOME").map(|home| home.join(subdir));
    match current_platform().0 {
        Os::Mac => var("XDG_CACHE_HOME").or_else(|| home_cache(Path::new("Library/Caches"))),
        Os::Linux => var("XDG_CACHE_HOME").or_else(|| home_cache(Path::new(".cache"))),
        Os::Windows => var("APPDATA"),
    }
    .map(Ok)
    .unwrap_or_else(|| {
        current_dir()
            .map_err(|err| format!("Failed to get current directory: {err}"))
            .map(|path| path.join("caches"))
    })
}

fn build_jdtls_data_path(base_directory: &Path, cache_key: &str) -> PathBuf {
    per_worktree_dir(base_directory, "jdtls", cache_key)
}

/// `<base_directory>/<prefix>-<sha1(worktree_root)>`: servers lock their data
/// directories, so every worktree needs its own.
pub fn per_worktree_dir(base_directory: &Path, prefix: &str, worktree_root: &str) -> PathBuf {
    base_directory.join(format!(
        "{prefix}-{}",
        proxy_common::contract::sha1_hex(worktree_root)
    ))
}

fn get_binary_name() -> &'static str {
    match current_platform().0 {
        Os::Windows => "jdtls.bat",
        _ => "jdtls",
    }
}

/// Return the JDTLS configuration directory bundled for the current platform.
fn get_shared_config_directory_name() -> &'static str {
    match current_platform() {
        (Os::Mac, Architecture::Aarch64) => "config_mac_arm",
        (Os::Mac, _) => "config_mac",
        (Os::Linux, Architecture::Aarch64) => "config_linux_arm",
        (Os::Linux, _) => "config_linux",
        (Os::Windows, _) => "config_win",
    }
}

fn get_shared_config_path(jdtls_base_directory: &Path) -> PathBuf {
    jdtls_base_directory.join(get_shared_config_directory_name())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::{
        UPDATE_CHECK_MARKER, fresh_cached_version, record_successful_update_check,
        test_util::unique_temp_dir,
    };

    fn temporary_jdtls_prefix(test_name: &str) -> PathBuf {
        unique_temp_dir(&format!("jdtls-{test_name}"))
    }

    fn create_complete_install(install_path: &Path) {
        let binary_path = jdtls_binary_path(install_path, "jdtls");
        fs::create_dir_all(binary_path.parent().unwrap()).unwrap();
        fs::write(binary_path, "").unwrap();
        fs::create_dir_all(install_path.join("config_linux")).unwrap();
        let launcher = install_path
            .join("plugins")
            .join("org.eclipse.equinox.launcher_1.0.0.jar");
        fs::create_dir_all(launcher.parent().unwrap()).unwrap();
        fs::write(launcher, "").unwrap();
    }

    #[test]
    fn incomplete_jdtls_install_is_not_reused() {
        let prefix = temporary_jdtls_prefix("incomplete");
        let version = "1.50.0";
        let install_path = prefix.join(version);

        let binary_path = jdtls_binary_path(&install_path, "jdtls");
        fs::create_dir_all(binary_path.parent().unwrap()).unwrap();
        fs::write(&binary_path, "").unwrap();

        assert_eq!(
            installed_jdtls_version(&prefix, version, "jdtls", "config_linux"),
            None
        );

        create_complete_install(&install_path);
        assert_eq!(
            installed_jdtls_version(&prefix, version, "jdtls", "config_linux"),
            Some(install_path)
        );

        let _ = fs::remove_dir_all(prefix);
    }

    #[test]
    fn complete_staging_install_replaces_incomplete_final_directory() {
        let prefix = temporary_jdtls_prefix("promotion");
        let install_path = prefix.join("1.50.0");
        let staging_path = prefix.join(".staging.tmp");
        fs::create_dir_all(&install_path).unwrap();
        fs::write(install_path.join("partial"), "").unwrap();
        create_complete_install(&staging_path);

        promote_staged(
            &staging_path,
            &install_path,
            |path| is_complete_jdtls_install(path, "jdtls", "config_linux"),
            "JDTLS",
        )
        .unwrap();

        assert!(!staging_path.exists());
        assert!(is_complete_jdtls_install(
            &install_path,
            "jdtls",
            "config_linux"
        ));
        assert!(!install_path.join("partial").exists());
        let _ = fs::remove_dir_all(prefix);
    }

    #[test]
    fn cached_tag_resolves_complete_install_without_build_metadata() {
        let prefix = temporary_jdtls_prefix("cache-flow");
        let version = "1.50.0";
        let update_check_path = prefix.join(UPDATE_CHECK_MARKER);
        record_successful_update_check(&update_check_path, version).unwrap();
        let cached_version = fresh_cached_version(&update_check_path).unwrap();
        let install_path = prefix.join(version);
        create_complete_install(&install_path);

        assert_eq!(cached_version, version);
        assert_eq!(
            installed_jdtls_version(&prefix, &cached_version, "jdtls", "config_linux"),
            Some(install_path)
        );
        let _ = fs::remove_dir_all(prefix);
    }

    #[test]
    fn jdtls_cleanup_preserves_active_staging_directories() {
        let prefix = temporary_jdtls_prefix("cleanup");
        let current = prefix.join("1.50.0");
        let old = prefix.join("1.49.0");
        let staging = prefix.join(".staging.tmp");
        fs::create_dir_all(&current).unwrap();
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&staging).unwrap();

        remove_all_directories_except(&prefix, "1.50.0").unwrap();

        assert!(current.exists());
        assert!(!old.exists());
        assert!(staging.exists());
        let _ = fs::remove_dir_all(prefix);
    }

    #[test]
    fn data_paths_are_stable_and_isolated_by_worktree() {
        let base_directory = Path::new("/tmp/custom-jdtls");
        let first = build_jdtls_data_path(base_directory, "/workspace/first");
        let first_again = build_jdtls_data_path(base_directory, "/workspace/first");
        let second = build_jdtls_data_path(base_directory, "/workspace/second");

        assert_eq!(first, first_again);
        assert_ne!(first, second);
        assert_eq!(first.parent(), Some(base_directory));
        assert!(
            first
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("jdtls-"))
        );
    }

    #[test]
    fn heap_args_validate_sizes_before_launch_and_preserve_swapping() {
        use serde_json::json;
        assert_eq!(jdtls_heap_args(&None).unwrap(), ["-Xms1G"]);
        let reversed = Some(json!({"min_memory": "2G", "max_memory": "0x100M"}));
        assert_eq!(
            jdtls_heap_args(&reversed).unwrap(),
            ["-Xms0x100M", "-Xmx2G"]
        );
        assert_eq!(parse_memory_value("1T"), Some(1u64 << 40));
        for value in [
            json!(1),
            json!(""),
            json!("-3g"),
            json!("2GB"),
            json!("18446744073709551615G"),
        ] {
            assert!(
                jdtls_heap_args(&Some(json!({"max_memory": value})))
                    .unwrap_err()
                    .contains("max_memory")
            );
        }
    }

    #[test]
    fn data_path_arguments_are_appended_as_a_pair() {
        let mut args = vec!["jdtls".to_string()];
        let data_path = Path::new("/tmp/custom-jdtls/jdtls-workspace");

        append_jdtls_data_args(&mut args, path_to_string(data_path).unwrap());

        assert_eq!(
            args,
            vec![
                "jdtls".to_string(),
                "-data".to_string(),
                data_path.to_string_lossy().to_string()
            ]
        );
    }
}
