use std::path::Path;

use zed_extension_api::{
    self as zed, LanguageServerId, Os, Worktree, current_platform,
    serde_json::{Value, json},
    settings::LspSettings,
};

use crate::util::{expand_home_path, shell_env_var};

/// The `lsp.<server>.settings` that apply to `worktree`.
pub fn lsp_settings(language_server_id: &LanguageServerId, worktree: &Worktree) -> Option<Value> {
    LspSettings::for_worktree(language_server_id.as_ref(), worktree)
        .ok()
        .and_then(|lsp_settings| lsp_settings.settings)
}

/// The `lsp.<server>.initialization_options` that apply to `worktree`, `{}`
/// when unset.
pub fn lsp_initialization_options(
    language_server_id: &LanguageServerId,
    worktree: &Worktree,
) -> zed::Result<Value> {
    LspSettings::for_worktree(language_server_id.as_ref(), worktree)
        .map(|lsp_settings| {
            lsp_settings
                .initialization_options
                .unwrap_or_else(|| json!({}))
        })
        .map_err(|err| format!("Failed to get LSP settings: {err}"))
}

#[derive(Debug, Clone, PartialEq, Default)]
pub enum CheckUpdates {
    #[default]
    Always,
    Once,
    Never,
}

pub fn get_java_home(configuration: &Option<Value>, worktree: &Worktree) -> Option<String> {
    // try to read the value from settings
    if let Some(configuration) = configuration
        && let Some(java_home) = configuration
            .pointer("/java_home")
            .or_else(|| configuration.pointer("/java/home")) // legacy support
            .and_then(|x| x.as_str())
    {
        match expand_home_path(worktree, java_home.to_string()) {
            Ok(home_path) => return Some(home_path),
            Err(err) => {
                println!("{err}");
            }
        };
    }

    // try to read the value from env
    shell_env_var(&worktree.shell_env(), "JAVA_HOME")
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn configured_jdtls_data_directory(configuration: &Option<Value>) -> Result<Option<&str>, String> {
    let Some(value) = configuration
        .as_ref()
        .and_then(|configuration| configuration.pointer("/data_directory"))
    else {
        return Ok(None);
    };

    let path = value
        .as_str()
        .ok_or_else(|| "JDTLS data_directory must be a string".to_string())?;
    if path.trim().is_empty() {
        return Err("JDTLS data_directory must not be empty".to_string());
    }

    Ok(Some(path))
}

/// macOS and Linux rely on [`Path::is_absolute`].
///
/// Windows requires custom logic to recognize:
/// - Drive paths: C:\... or C:/...
/// - UNC paths: \\server\share\... or //server/share/..
pub fn is_absolute_data_directory(path: &str, os: Os) -> bool {
    match os {
        Os::Windows => {
            let bytes = path.as_bytes();
            path.starts_with(r"\\")
                || path.starts_with("//")
                || (bytes.len() >= 3
                    && bytes[0].is_ascii_alphabetic()
                    && bytes[1] == b':'
                    && matches!(bytes[2], b'/' | b'\\'))
        }
        Os::Mac | Os::Linux => Path::new(path).is_absolute(),
    }
}

/// `path` if it is absolute on `os`; `setting` names it in the error.
fn require_absolute(setting: &str, path: String, os: Os) -> Result<String, String> {
    if is_absolute_data_directory(&path, os) {
        Ok(path)
    } else {
        Err(format!("{setting} must be an absolute path: {path}"))
    }
}

/// Returns the parent directory where per-worktree JDTLS data directories are stored.
pub fn get_jdtls_data_directory(
    configuration: &Option<Value>,
    worktree: &Worktree,
) -> Result<Option<String>, String> {
    let Some(data_directory) = configured_jdtls_data_directory(configuration)? else {
        return Ok(None);
    };
    let path = expand_home_path(worktree, data_directory.to_string())
        .map_err(|err| format!("Failed to expand JDTLS data_directory: {err}"))?;

    require_absolute("JDTLS data_directory", path, current_platform().0).map(Some)
}

pub fn is_java_autodownload(configuration: &Option<Value>) -> bool {
    configuration
        .as_ref()
        .and_then(|configuration| {
            configuration
                .pointer("/jdk_auto_download")
                .and_then(|enabled| enabled.as_bool())
        })
        .unwrap_or(false)
}

pub fn is_lombok_enabled(configuration: &Option<Value>) -> bool {
    configuration
        .as_ref()
        .and_then(|configuration| {
            configuration
                .pointer("/lombok_support")
                .or_else(|| configuration.pointer("/java/jdt/ls/lombokSupport/enabled")) // legacy support
                .and_then(|enabled| enabled.as_bool())
        })
        .unwrap_or(true)
}

pub fn get_check_updates(configuration: &Option<Value>) -> CheckUpdates {
    if let Some(configuration) = configuration
        && let Some(mode_str) = configuration
            .pointer("/check_updates")
            .and_then(|x| x.as_str())
            .map(|s| s.to_lowercase())
    {
        return match mode_str.as_str() {
            "once" => CheckUpdates::Once,
            "never" => CheckUpdates::Never,
            "always" => CheckUpdates::Always,
            _ => CheckUpdates::default(),
        };
    }
    CheckUpdates::default()
}

pub fn jdtls_string_setting<'a>(
    configuration: &'a Option<Value>,
    key: &str,
) -> Result<Option<&'a str>, String> {
    let Some(value) = configuration
        .as_ref()
        .and_then(|settings| settings.get(key))
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    let value = value
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("JDTLS {key} must be a non-empty string"))?;
    Ok(Some(value))
}

pub fn jdtls_path_setting(
    configuration: &Option<Value>,
    worktree: &Worktree,
    key: &str,
) -> Result<Option<String>, String> {
    jdtls_string_setting(configuration, key)?
        .map(|path| expand_home_path(worktree, path.to_owned()))
        .transpose()
}

pub fn get_java_debug_jar(configuration: &Option<Value>, worktree: &Worktree) -> Option<String> {
    configured_path(configuration, worktree, "/java_debug_jar")
}

pub fn get_lsp_proxy_path(configuration: &Option<Value>, worktree: &Worktree) -> Option<String> {
    configured_path(configuration, worktree, "/lsp_proxy_path")
}

/// Path to a local `gradle-lsp-bridge` binary, overriding the downloaded one.
pub fn get_gradle_bridge_path(
    configuration: &Option<Value>,
    worktree: &Worktree,
) -> Option<String> {
    configured_path(configuration, worktree, "/gradle_bridge_path")
}

/// Root of a local `intellij-server` installation (the directory containing
/// `bin/intellij-server`), overriding the downloaded one.
pub fn get_intellij_server_path(
    configuration: &Option<Value>,
    worktree: &Worktree,
) -> Option<String> {
    configured_path(configuration, worktree, "/intellij_server_path")
}

/// Parent directory for the IntelliJ server's per-worktree system
/// directories (`<parent>/intellij-<worktree hash>`). Must be absolute: each
/// server locks its system directory, so it can never be shared between
/// worktrees.
pub fn get_intellij_system_directory(
    configuration: &Option<Value>,
    worktree: &Worktree,
) -> Result<Option<String>, String> {
    configured_path(configuration, worktree, "/system_path")
        .map(|path| require_absolute("IntelliJ system_path", path, current_platform().0))
        .transpose()
}

/// The string setting at `pointer`, with `~` expanded.
pub fn configured_path(
    configuration: &Option<Value>,
    worktree: &Worktree,
    pointer: &str,
) -> Option<String> {
    let path = configuration.as_ref()?.pointer(pointer)?.as_str()?;
    match expand_home_path(worktree, path.to_string()) {
        Ok(path) => Some(path),
        Err(err) => {
            println!("{err}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use zed_extension_api::serde_json::json;

    use zed_extension_api::Os;

    use super::{
        configured_jdtls_data_directory, is_absolute_data_directory, jdtls_string_setting,
        require_absolute,
    };

    #[test]
    fn optional_launch_settings_allow_an_unset_value_and_report_invalid_overrides() {
        for settings in [json!({}), json!({"jdtls_launcher":null})] {
            assert_eq!(
                jdtls_string_setting(&Some(settings), "jdtls_launcher"),
                Ok(None)
            );
        }
        for value in [json!(false), json!("  ")] {
            assert!(
                jdtls_string_setting(&Some(json!({"jdtls_launcher":value})), "jdtls_launcher")
                    .unwrap_err()
                    .contains("jdtls_launcher")
            );
        }
    }

    #[test]
    fn configured_data_directory_distinguishes_absent_configuration() {
        assert_eq!(configured_jdtls_data_directory(&None), Ok(None));
        assert_eq!(configured_jdtls_data_directory(&Some(json!({}))), Ok(None));
    }

    #[test]
    fn configured_data_directory_accepts_non_empty_strings() {
        let configuration = Some(json!({ "data_directory": "/tmp/jdtls" }));

        assert_eq!(
            configured_jdtls_data_directory(&configuration),
            Ok(Some("/tmp/jdtls"))
        );
    }

    #[test]
    fn configured_data_directory_rejects_empty_values() {
        let empty_error =
            configured_jdtls_data_directory(&Some(json!({ "data_directory": "" }))).unwrap_err();
        let whitespace_error =
            configured_jdtls_data_directory(&Some(json!({ "data_directory": "  " }))).unwrap_err();

        assert_eq!(empty_error, "JDTLS data_directory must not be empty");
        assert_eq!(whitespace_error, "JDTLS data_directory must not be empty");
    }

    #[test]
    fn configured_data_directory_rejects_non_string_values() {
        let error =
            configured_jdtls_data_directory(&Some(json!({ "data_directory": true }))).unwrap_err();

        assert_eq!(error, "JDTLS data_directory must be a string");
    }

    #[test]
    fn data_directory_validation_rejects_relative_paths() {
        assert_eq!(
            require_absolute("JDTLS data_directory", "tmp/jdtls".to_string(), Os::Linux),
            Err("JDTLS data_directory must be an absolute path: tmp/jdtls".to_string())
        );
        assert_eq!(
            require_absolute(
                "JDTLS data_directory",
                r"Opt\zed-jdtls".to_string(),
                Os::Windows
            ),
            Err(r"JDTLS data_directory must be an absolute path: Opt\zed-jdtls".to_string())
        );
    }

    #[test]
    fn data_directory_requires_platform_absolute_paths() {
        assert!(is_absolute_data_directory("/tmp/jdtls", Os::Linux));
        assert!(!is_absolute_data_directory("tmp/jdtls", Os::Linux));
        assert!(is_absolute_data_directory(r"C:\Opt\zed-jdtls", Os::Windows));
        assert!(is_absolute_data_directory("C:/Opt/zed-jdtls", Os::Windows));
        assert!(is_absolute_data_directory(
            r"\\server\share\zed-jdtls",
            Os::Windows
        ));
        assert!(!is_absolute_data_directory(r"Opt\zed-jdtls", Os::Windows));
    }
}
