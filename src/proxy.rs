use std::{
    fs::{self, metadata},
    path::PathBuf,
};

use zed_extension_api::{
    self as zed, DownloadedFileType, LanguageServerId, LanguageServerInstallationStatus,
    set_language_server_installation_status,
};

use crate::util::{
    NATIVE_BIN_DIR, extension_release_version, find_native_binary, platform_asset_name,
    platform_exec_name, remove_all_directories_except,
};

const PROXY_BINARY: &str = "java-lsp-proxy";
const PROXY_INSTALL_PATH: &str = NATIVE_BIN_DIR;
const GITHUB_REPO: &str = "zed-extensions/java";

pub struct Proxy;

impl Proxy {
    pub fn new() -> Self {
        Self
    }

    pub fn binary_path(
        &mut self,
        configured_path: Option<String>,
        language_server_id: &LanguageServerId,
    ) -> zed::Result<String> {
        if let Some(path) = configured_path {
            return Ok(path);
        }
        let path = match self.find_local() {
            Some(path) => path,
            None => self.download(&extension_release_version(), language_server_id)?,
        };
        Ok(path.to_string_lossy().to_string())
    }

    /// Find a development override or the proxy matching the extension release.
    fn find_local(&self) -> Option<PathBuf> {
        find_native_binary(&proxy_exec())
    }

    /// Download and validate the proxy asset for the specified extension release.
    fn download(
        &mut self,
        version: &str,
        language_server_id: &LanguageServerId,
    ) -> zed::Result<PathBuf> {
        let (name, file_type) = asset_name()?;
        let bin_path = format!("{PROXY_INSTALL_PATH}/{version}/{}", proxy_exec());

        if metadata(&bin_path).is_ok_and(|metadata| metadata.is_file()) {
            return Ok(PathBuf::from(bin_path));
        }
        if metadata(&bin_path).is_ok_and(|metadata| metadata.is_dir()) {
            fs::remove_dir_all(&bin_path)
                .map_err(|err| format!("Failed to remove invalid proxy path {bin_path}: {err}"))?;
        }

        let version_dir = format!("{PROXY_INSTALL_PATH}/{version}");
        let download_url =
            format!("https://github.com/{GITHUB_REPO}/releases/download/{version}/{name}");

        set_language_server_installation_status(
            language_server_id,
            &LanguageServerInstallationStatus::Downloading,
        );

        zed::download_file(&download_url, &version_dir, file_type)
            .map_err(|err| format!("Failed to download proxy: {err}"))?;

        if !metadata(&bin_path).is_ok_and(|metadata| metadata.is_file()) {
            return Err(format!(
                "Downloaded proxy archive did not contain {bin_path}"
            ));
        }
        zed::make_file_executable(&bin_path)
            .map_err(|err| format!("Failed to make proxy executable at {bin_path}: {err}"))?;
        set_language_server_installation_status(
            language_server_id,
            &LanguageServerInstallationStatus::None,
        );
        let _ = remove_all_directories_except(PROXY_INSTALL_PATH, version);

        Ok(PathBuf::from(bin_path))
    }
}

fn asset_name() -> zed::Result<(String, DownloadedFileType)> {
    platform_asset_name(PROXY_BINARY)
}

fn proxy_exec() -> String {
    platform_exec_name(PROXY_BINARY)
}
