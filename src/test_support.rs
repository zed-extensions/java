use std::{
    fs,
    path::{Path, PathBuf},
};

use zed_extension_api::{
    self as zed, DownloadedFileType, LanguageServerId, Worktree,
    serde_json::{Value, json},
};

use proxy_common::contract::JavaServer;

use crate::{
    downloadable::Downloadable,
    lsp::execute_command,
    util::{open_vsx_vsix_url, promote_staged, staging_path, with_download_status},
};

const VERSION: &str = "0.47.0";

pub fn prepare(
    language_server_id: &LanguageServerId,
    worktree: &Worktree,
    host: Option<&Path>,
) -> zed::Result<String> {
    execute_command::<Value>(
        JavaServer::Jdtls,
        &worktree.root_path(),
        "java.project.getAll",
        Some(json!([])),
    )
    .map_err(|error| {
        format!("JDTLS is not responding for this workspace. Check its launcher and language server log, then restart JDTLS: {error}")
    })?;
    let mut test_runner = TestRunner;
    let directory = test_runner.get_or_download(language_server_id, &None, worktree)?;
    let (mut bundles, runner) = load_installation(&directory)?;
    if let Some(host) = host {
        let plugins = host.join("plugins");
        bundles.retain(|bundle| {
            !Path::new(bundle)
                .file_name()
                .is_some_and(|name| plugins.join(name).is_file())
        });
    }
    let loaded = execute_command::<bool>(
        JavaServer::Jdtls,
        &worktree.root_path(),
        "java.reloadBundles",
        Some(json!([bundles])),
    )
    .map_err(|error| format!("Failed to load Java Test Runner in JDTLS: {error}"))?;
    if !loaded {
        return Err("JDTLS could not load the Java Test Runner; check the JDTLS log".into());
    }
    Ok(runner)
}

struct TestRunner;

impl Downloadable for TestRunner {
    const INSTALL_PATH: &'static str = "java-test";
    const PINNED_VERSION: Option<&'static str> = Some(VERSION);

    fn get_or_download(
        &mut self,
        language_server_id: &LanguageServerId,
        _configuration: &Option<Value>,
        worktree: &Worktree,
    ) -> zed::Result<PathBuf> {
        match self.find_local() {
            Some(path) => Ok(path),
            None => self.download(VERSION, language_server_id, worktree),
        }
    }

    fn find_local(&self) -> Option<PathBuf> {
        let directory = std::env::current_dir()
            .ok()?
            .join(Self::INSTALL_PATH)
            .join(VERSION);
        load_installation(&directory).ok().map(|_| directory)
    }

    fn download(
        &mut self,
        version: &str,
        language_server_id: &LanguageServerId,
        _worktree: &Worktree,
    ) -> zed::Result<PathBuf> {
        let prefix = std::env::current_dir()
            .map_err(|error| error.to_string())?
            .join(Self::INSTALL_PATH);
        let directory = prefix.join(version);
        let staging = staging_path(&prefix, version)?;
        let url = open_vsx_vsix_url("vscjava", "vscode-java-test", version);
        let installed = with_download_status(language_server_id, || {
            zed::download_file(&url, &staging.to_string_lossy(), DownloadedFileType::Zip).map_err(
                |error| format!("Failed to install Java Test Runner {version}: {error}"),
            )?;
            promote_staged(
                &staging,
                &directory,
                |path| load_installation(path).is_ok(),
                "Java Test Runner",
            )
        });
        let _ = fs::remove_dir_all(&staging);
        installed?;
        Ok(directory)
    }
}

fn load_installation(directory: &std::path::Path) -> zed::Result<(Vec<String>, String)> {
    let extension = directory.join("extension");
    let manifest: Value = serde_json::from_slice(
        &fs::read(extension.join("package.json")).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    let paths = manifest
        .pointer("/contributes/javaExtensions")
        .and_then(Value::as_array)
        .ok_or("Java Test Runner manifest has no Java extensions")?;
    if paths.is_empty() {
        return Err("Java Test Runner contains no language server bundles".into());
    }
    let bundles = paths
        .iter()
        .map(|path| {
            let path = path.as_str().ok_or("Invalid Java test bundle path")?;
            let relative = PathBuf::from(path);
            if relative.is_absolute()
                || relative
                    .components()
                    .any(|component| matches!(component, std::path::Component::ParentDir))
            {
                return Err("Invalid Java test bundle path".into());
            }
            let path = extension.join(relative);
            if !path.is_file() {
                return Err(format!("Java test bundle is missing: {}", path.display()));
            }
            Ok(path.to_string_lossy().into_owned())
        })
        .collect::<zed::Result<Vec<_>>>()?;
    let runner = extension.join("server/com.microsoft.java.test.runner-jar-with-dependencies.jar");
    if !runner.is_file() {
        return Err("Java TestNG runner is missing".into());
    }
    Ok((bundles, runner.to_string_lossy().into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installation_rejects_bundle_paths_outside_the_extension() {
        let directory = crate::util::test_util::unique_temp_dir("java-test-manifest");
        fs::create_dir_all(directory.join("extension")).unwrap();
        fs::write(
            directory.join("extension/package.json"),
            json!({
                "contributes": {"javaExtensions": ["../../outside.jar"]}
            })
            .to_string(),
        )
        .unwrap();

        let error = load_installation(&directory).unwrap_err();

        assert!(error.contains("Invalid Java test bundle path"));
        fs::remove_dir_all(directory).unwrap();
    }
}
