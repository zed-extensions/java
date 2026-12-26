use std::{
    fs,
    path::{Path, PathBuf},
};

use zed_extension_api::{self as zed, DownloadedFileType, LanguageServerId, Worktree};

use crate::{
    downloadable::Downloadable,
    util::{
        create_path_if_not_exists, open_vsx_vsix_url, promote_staged, remove_all_files_except,
        staging_path, with_download_status,
    },
};

const INSTALL_PATH: &str = "gradle-ls";
const SUPPORTED_VERSION: &str = "3.18.0";

pub struct GradleLs;

impl Downloadable for GradleLs {
    const INSTALL_PATH: &'static str = INSTALL_PATH;
    // The bridge protocol is coupled to vscode-gradle 3.18. Do not allow the
    // shared update-check cache to substitute an incompatible version.
    const PINNED_VERSION: Option<&'static str> = Some(SUPPORTED_VERSION);

    fn find_local(&self) -> Option<PathBuf> {
        find_supported_installation(Path::new(INSTALL_PATH))
    }

    fn download(
        &mut self,
        version: &str,
        language_server_id: &LanguageServerId,
        _worktree: &Worktree,
    ) -> zed::Result<PathBuf> {
        let prefix = Path::new(INSTALL_PATH);
        let version_dir = prefix.join(version);
        let lib_dir = version_dir.join("lib");
        if lib_dir.is_dir() {
            return Ok(version_dir);
        }

        let staging = staging_path(prefix, version)?;
        let download_url = open_vsx_vsix_url("vscjava", "vscode-gradle", version);
        let installed = with_download_status(language_server_id, || {
            create_path_if_not_exists(&version_dir)
                .map_err(|err| format!("Failed to create Gradle LS directory: {err}"))?;
            zed::download_file(
                &download_url,
                &staging.to_string_lossy(),
                DownloadedFileType::Zip,
            )
            .map_err(|err| format!("Failed to download Gradle LS VSIX: {err}"))?;
            // The VSIX (a zip) holds the server jars in extension/lib/.
            promote_staged(
                &staging.join("extension").join("lib"),
                &lib_dir,
                Path::is_dir,
                "Gradle LS",
            )
        });
        let _ = fs::remove_dir_all(&staging);
        installed?;

        let _ = remove_all_files_except(INSTALL_PATH, version);
        Ok(version_dir)
    }
}

fn find_supported_installation(install_path: &Path) -> Option<PathBuf> {
    let version_dir = install_path.join(SUPPORTED_VERSION);
    version_dir.join("lib").is_dir().then_some(version_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_install_path() -> PathBuf {
        crate::util::test_util::unique_temp_dir("gradle-ls-version-test")
    }

    #[test]
    fn local_installation_only_accepts_supported_version() {
        let install_path = temp_install_path();
        std::fs::create_dir_all(install_path.join("3.17.0/lib")).unwrap();
        assert_eq!(find_supported_installation(&install_path), None);

        let supported = install_path.join(SUPPORTED_VERSION);
        std::fs::create_dir_all(supported.join("lib")).unwrap();
        assert_eq!(find_supported_installation(&install_path), Some(supported));

        std::fs::remove_dir_all(install_path).unwrap();
    }
}
