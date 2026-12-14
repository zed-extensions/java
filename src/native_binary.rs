use std::{fs, path::PathBuf};

use zed_extension_api::{self as zed, LanguageServerId};

use crate::util::{
    NATIVE_BIN_DIR, extension_release_version, find_native_binary, platform_asset_name,
    platform_exec_name, remove_all_directories_except, with_download_status,
};

const GITHUB_REPO: &str = "zed-extensions/java";

/// A native helper binary published with each extension release
/// (`jdtls-proxy`, `intellij-proxy`, `gradle-lsp-bridge`): an explicit setting wins, then a
/// local copy matching the release, else the release asset is downloaded.
pub struct NativeBinary {
    name: &'static str,
}

impl NativeBinary {
    pub const INTELLIJ_PROXY: Self = Self {
        name: "intellij-proxy",
    };

    pub const JDTLS_PROXY: Self = Self {
        name: "jdtls-proxy",
    };

    /// The bridge between Zed and the Gradle Language Server, which drives
    /// the real `gradle-server.jar` over JSON-RPC.
    pub const GRADLE_BRIDGE: Self = Self {
        name: "gradle-lsp-bridge",
    };

    pub fn binary_path(
        &self,
        configured_path: Option<String>,
        language_server_id: &LanguageServerId,
    ) -> zed::Result<String> {
        if let Some(path) = configured_path {
            return Ok(path);
        }
        let exec = platform_exec_name(self.name);
        let path = match find_native_binary(&exec) {
            Some(path) => path,
            None => self.download(&extension_release_version(), &exec, language_server_id)?,
        };
        Ok(path.to_string_lossy().to_string())
    }

    /// Download and validate the asset for the specified extension release.
    fn download(
        &self,
        version: &str,
        exec: &str,
        language_server_id: &LanguageServerId,
    ) -> zed::Result<PathBuf> {
        let name = self.name;
        let (asset, file_type) = platform_asset_name(name)?;
        let version_dir = format!("{NATIVE_BIN_DIR}/{version}");
        let bin_path = format!("{version_dir}/{exec}");

        if fs::metadata(&bin_path).is_ok_and(|metadata| metadata.is_file()) {
            return Ok(PathBuf::from(bin_path));
        }
        if fs::metadata(&bin_path).is_ok_and(|metadata| metadata.is_dir()) {
            fs::remove_dir_all(&bin_path)
                .map_err(|err| format!("Failed to remove invalid {name} path {bin_path}: {err}"))?;
        }

        let download_url =
            format!("https://github.com/{GITHUB_REPO}/releases/download/{version}/{asset}");
        with_download_status(language_server_id, || {
            zed::download_file(&download_url, &version_dir, file_type)
                .map_err(|err| format!("Failed to download {name}: {err}"))?;
            if !fs::metadata(&bin_path).is_ok_and(|metadata| metadata.is_file()) {
                return Err(format!(
                    "Downloaded {name} archive did not contain {bin_path}"
                ));
            }
            zed::make_file_executable(&bin_path)
                .map_err(|err| format!("Failed to make {name} executable at {bin_path}: {err}"))
        })?;
        let _ = remove_all_directories_except(NATIVE_BIN_DIR, version);

        Ok(PathBuf::from(bin_path))
    }
}
