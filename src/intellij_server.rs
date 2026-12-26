use std::path::{Path, PathBuf};

use proxy_common::{
    contract::{DECOMPILED_DIR, INTELLIJ_ACCEPT_EULA, LIBRARY_SOURCES_DIR},
    zed_file_uri,
};
use zed_extension_api::{
    self as zed, CodeLabel, CodeLabelSpan, LanguageServerId, Os, Worktree, current_platform,
    lsp::{Completion, CompletionKind},
    serde_json::{Map, Value, json},
    settings::LspSettings,
};

use crate::{
    config::{get_lsp_proxy_path, lsp_settings, require_absolute},
    downloadable::Downloadable,
    intellij::{Intellij, launcher_path},
    intellij_config,
    jdtls::{default_cache_base_dir, per_worktree_dir},
    language_server::LanguageServer,
    native_binary::NativeBinary,
    util::{
        ArgsStringOrList, expand_home, get_curr_dir, path_to_string, refuse_cache_worktree,
        shell_env_var,
    },
};

/// Returned when the user listed `intellij` in `language_servers` (it is
/// opt-in via `opt_in_languages`) but has not accepted the agreement yet.
/// Returned before anything is downloaded. `"!intellij"` also stops the
/// server on Zed versions that ignore `opt_in_languages`.
const NOT_ACCEPTED: &str = "The IntelliJ language server is proprietary, requires an IntelliJ \
IDEA Ultimate or All Products Pack subscription, and is governed by the JetBrains User Agreement. \
To use it, set `lsp.intellij.settings.accept_eula` to `true`. To stop using it, add \
`\"!intellij\"` to `languages.Java.language_servers` (for example \
`[\"!intellij\", \"...\"]`).";

const DATA_SHARING_VALUES: &[&str] = &["none", "anonymous", "test", "full"];
const REGION_VALUES: &[&str] = &[
    "africa",
    "americas",
    "apac",
    "china",
    "europe",
    "middle_east",
    "oceania",
];

pub struct IntellijServer {
    intellij: Intellij,
    proxy: NativeBinary,
}

impl IntellijServer {
    pub fn new() -> Self {
        Self {
            intellij: Intellij,
            proxy: NativeBinary::INTELLIJ_PROXY,
        }
    }
}

impl LanguageServer for IntellijServer {
    const SERVER_ID: &'static str = "intellij";

    fn command(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> zed::Result<zed::Command> {
        refuse_cache_worktree(
            worktree,
            &[LIBRARY_SOURCES_DIR, DECOMPILED_DIR],
            "the IntelliJ language server",
        )?;

        let configuration = lsp_settings(language_server_id, worktree);

        if !is_eula_accepted(&configuration) {
            return Err(NOT_ACCEPTED.to_string());
        }

        let os = current_platform().0;
        let shell_env = worktree.shell_env();
        let expand_path = |path: &str| {
            expand_home(path.to_owned(), os, || {
                shell_env_var(&shell_env, "HOME").map(str::to_owned)
            })
        };
        let path_setting = |key| {
            setting_str(&configuration, key)?
                .map(expand_path)
                .transpose()
        };
        let mut server_args = privacy_args(&configuration)?;
        server_args.extend(ca_certificate_args(&configuration, expand_path)?);
        let inherited = shell_env_var(&shell_env, "IJ_JAVA_OPTIONS").map(str::to_owned);
        let env = launch_env(&configuration, inherited, path_setting("license_file")?)?;

        // The server locks its system directory, so every worktree needs its own.
        let system_parent = match path_setting("system_path")? {
            Some(path) => PathBuf::from(require_absolute("IntelliJ system_path", path, os)?),
            None => default_cache_base_dir(worktree)
                .map_err(|err| format!("Failed to determine IntelliJ system path: {err}"))?,
        };
        let system_path = path_to_string(system_path_in(&system_parent, &worktree.root_path()))?;
        let workdir = path_to_string(get_curr_dir()?)?;
        // WASI treats Windows drive paths as relative. Join only managed installations.
        let server_root = match path_setting("intellij_server_path")? {
            Some(path) => PathBuf::from(path),
            None => {
                let root = self
                    .intellij
                    .get_or_download(language_server_id, &configuration, worktree)
                    .map_err(|err| format!("Failed to get the IntelliJ language server: {err}"))?;
                Path::new(&workdir).join(root)
            }
        };
        let launcher = path_to_string(launcher_path(&server_root, os))?;

        // The proxy owns the server's stdio: it rewrites `jar:` library URIs
        // into openable files (`<workdir> <launcher> [launcher args...]`).
        let custom_proxy = get_lsp_proxy_path(&configuration, worktree);
        let proxy_path = self
            .proxy
            .binary_path(custom_proxy, language_server_id)
            .map_err(|err| format!("Failed to get proxy binary path: {err}"))?;

        let mut args = vec![
            workdir,
            launcher,
            INTELLIJ_ACCEPT_EULA.to_string(),
            "--stdio".to_string(),
            "--system-path".to_string(),
            system_path,
        ];
        args.extend(server_args);
        Ok(zed::Command {
            command: proxy_path,
            args,
            env,
        })
    }

    fn initialization_options(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> zed::Result<Option<Value>> {
        let lsp_settings = LspSettings::for_worktree(language_server_id.as_ref(), worktree).ok();
        let settings = lsp_settings
            .as_ref()
            .and_then(|lsp_settings| lsp_settings.settings.clone());
        let user_options =
            lsp_settings.and_then(|lsp_settings| lsp_settings.initialization_options);
        Ok(Some(initialization_options(
            settings,
            user_options,
            &worktree.root_path(),
            current_platform().0,
        )))
    }

    /// The server pulls VS Code-style dotted sections (`jetbrains.java`, …)
    /// with `workspace/configuration`; see [`intellij_config`] for how the
    /// user's settings are shaped so Zed's literal-key lookup resolves them.
    fn workspace_configuration(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> zed::Result<Option<Value>> {
        let settings = lsp_settings(language_server_id, worktree);
        Ok(Some(intellij_config::workspace_configuration(settings)))
    }

    /// The server puts IntelliJ's lookup presentation into `labelDetails`:
    /// the tail text (` (java.util)`, `(String name)`) in `detail` and the
    /// type text (`List<Customer>`) in `description`. Zed's fallback label
    /// drops the tail, so imports of same-named classes look identical.
    fn label_for_completion(
        &self,
        _language_server_id: &LanguageServerId,
        completion: Completion,
    ) -> Option<CodeLabel> {
        let details = completion.label_details.as_ref();
        Some(completion_label(
            &completion.label,
            details.and_then(|details| details.detail.as_deref()),
            details.and_then(|details| details.description.as_deref()),
            completion.kind,
        ))
    }
}

/// `<label><tail> <type>`, filtered on the label alone.
fn completion_label(
    label: &str,
    tail: Option<&str>,
    type_text: Option<&str>,
    kind: Option<CompletionKind>,
) -> CodeLabel {
    let mut spans = vec![CodeLabelSpan::literal(label, highlight_for(kind))];
    if let Some(tail) = tail.filter(|tail| !tail.is_empty()) {
        spans.push(CodeLabelSpan::literal(tail, None));
    }
    if let Some(type_text) = type_text.filter(|text| !text.is_empty()) {
        spans.push(CodeLabelSpan::literal(" ", None));
        spans.push(CodeLabelSpan::literal(type_text, Some("type".into())));
    }
    CodeLabel {
        code: String::new(),
        spans,
        filter_range: (0..label.len()).into(),
    }
}

fn highlight_for(kind: Option<CompletionKind>) -> Option<String> {
    let name = match kind? {
        CompletionKind::Class
        | CompletionKind::Interface
        | CompletionKind::Enum
        | CompletionKind::Struct
        | CompletionKind::TypeParameter => "type",
        CompletionKind::Method | CompletionKind::Function | CompletionKind::Constructor => {
            "function"
        }
        CompletionKind::Field | CompletionKind::Property => "property",
        CompletionKind::Variable => "variable",
        CompletionKind::Constant | CompletionKind::EnumMember => "constant",
        CompletionKind::Keyword => "keyword",
        _ => return None,
    };
    Some(name.to_string())
}

/// `accept_eula` is a plain boolean: only `true` accepts.
fn is_eula_accepted(configuration: &Option<Value>) -> bool {
    configuration
        .as_ref()
        .and_then(|configuration| configuration.pointer("/accept_eula"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn system_path_in(parent: &Path, worktree_root: &str) -> PathBuf {
    per_worktree_dir(parent, "intellij", worktree_root)
}

/// Build `initializationOptions` the way the official VS Code client does
/// (`sanitizedInitializationSettings`): the server reads build tool, JDK,
/// project and completion settings here, not from `workspace/configuration`.
/// User-provided `initialization_options` win. URIs are spelled like Zed's
/// (`zed_file_uri`): the server matches `buildTools` keys against the root
/// URI it received verbatim.
fn initialization_options(
    settings: Option<Value>,
    user_options: Option<Value>,
    root: &str,
    os: Os,
) -> Value {
    let settings = settings
        .map(intellij_config::expand_dotted_keys)
        .unwrap_or(Value::Null);
    let intellij = settings.get("intellij").cloned().unwrap_or(Value::Null);
    let mut options = Map::new();
    options.insert("importInspectionProfile".into(), json!(true));

    if let Some(build_tool) = intellij.get("buildTool").and_then(Value::as_str) {
        let root_uri = zed_file_uri(root, os == Os::Windows);
        options.insert("buildTools".into(), json!({ root_uri: build_tool }));
    }
    if let Some(sdk) = intellij
        .get("jdkForSymbolResolution")
        .and_then(Value::as_str)
    {
        options.insert("defaultSdk".into(), json!(sdk));
    }
    if let Some(projects) = intellij.get("projects").filter(|value| value.is_array()) {
        options.insert("projects".into(), projects.clone());
    }
    if let Some(completion) = intellij.get("completion").filter(|value| value.is_object()) {
        options.insert("completion".into(), completion.clone());
    }
    if let Some(disable) = intellij
        .get("disableRocksDBWriteAheadLog")
        .and_then(Value::as_bool)
    {
        options.insert("disableRocksDBWriteAheadLog".into(), json!(disable));
    }
    if let Some(fork) = intellij.get("forkFromWorkspace").and_then(Value::as_str) {
        options.insert(
            "fromWorkspace".into(),
            json!(zed_file_uri(fork, os == Os::Windows)),
        );
    }

    if let Some(Value::Object(user)) = user_options {
        options.extend(user);
    }
    Value::Object(options)
}

fn setting_str<'a>(configuration: &'a Option<Value>, key: &str) -> zed::Result<Option<&'a str>> {
    configuration
        .as_ref()
        .and_then(|settings| settings.get(key))
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| format!("Expected a string for `lsp.intellij.settings.{key}`"))
        })
        .transpose()
}

fn validated<'a>(
    configuration: &'a Option<Value>,
    key: &str,
    allowed: &[&str],
) -> zed::Result<Option<&'a str>> {
    match setting_str(configuration, key)? {
        Some(value) if !allowed.contains(&value) => Err(format!(
            "Invalid `lsp.intellij.settings.{key}` value \"{value}\"; expected one of: {}",
            allowed.join(", ")
        )),
        value => Ok(value),
    }
}

/// Data-sharing and region are passed as flags so a stray
/// `INTELLIJ_DATA_SHARING`/`INTELLIJ_REGION` in the shell environment cannot
/// override the user's choice. Data sharing is always explicit (default
/// `none`).
fn privacy_args(configuration: &Option<Value>) -> zed::Result<Vec<String>> {
    let data_sharing =
        validated(configuration, "data_sharing", DATA_SHARING_VALUES)?.unwrap_or("none");
    let mut args = vec!["--data-sharing".to_string(), data_sharing.to_string()];
    if let Some(region) = validated(configuration, "region", REGION_VALUES)? {
        args.extend(["--region".to_string(), region.to_string()]);
    }
    Ok(args)
}

/// `ca_certificates`: CA files the server trusts in addition to the system's,
/// e.g. the private CA of a company license server.
fn ca_certificate_args(
    configuration: &Option<Value>,
    expand_path: impl Fn(&str) -> zed::Result<String>,
) -> zed::Result<Vec<String>> {
    let Some(value) = configuration
        .as_ref()
        .and_then(|configuration| configuration.get("ca_certificates"))
    else {
        return Ok(Vec::new());
    };
    let paths: Vec<String> = serde_json::from_value(value.clone()).map_err(|err| {
        format!("`lsp.intellij.settings.ca_certificates` must be a list of file paths: {err}")
    })?;
    let mut args = Vec::new();
    for path in paths {
        args.extend(["--ca-certificate".to_string(), expand_path(&path)?]);
    }
    Ok(args)
}

/// Environment the official VS Code extension sets for the server.
fn launch_env(
    configuration: &Option<Value>,
    inherited_java_options: Option<String>,
    license_file: Option<String>,
) -> zed::Result<Vec<(String, String)>> {
    let mut env = Vec::new();

    let jvm_args = configuration
        .as_ref()
        .and_then(|configuration| configuration.get("jvm_args"))
        .cloned()
        .map(serde_json::from_value::<ArgsStringOrList>)
        .transpose()
        .map_err(|err| format!("Invalid `lsp.intellij.settings.jvm_args`: {err}"))?
        .map(|args| match args {
            ArgsStringOrList::String(args) => args,
            ArgsStringOrList::List(args) => args
                .iter()
                .map(|arg| shell_quote(arg))
                .collect::<Vec<_>>()
                .join(" "),
        })
        .filter(|args| !args.trim().is_empty());
    let java_options = match (inherited_java_options.filter(|o| !o.is_empty()), jvm_args) {
        (Some(inherited), Some(args)) => Some(format!("{inherited} {args}")),
        (inherited, args) => args.or(inherited),
    };
    if let Some(java_options) = java_options {
        env.push(("IJ_JAVA_OPTIONS".to_string(), java_options));
    }
    if let Some(license_file) = license_file {
        env.push(("INTELLIJ_SERVER_LICENSE_FILE".to_string(), license_file));
    }
    if let Some(license_server) = setting_str(configuration, "license_server")? {
        env.push((
            "JETBRAINS_LICENSE_SERVER".to_string(),
            license_server.to_string(),
        ));
    }

    Ok(env)
}

/// Quote one JVM argument for `IJ_JAVA_OPTIONS`, which the server's launcher
/// splits with POSIX shell rules (like the VS Code client's
/// `shellQuoteIfNeeded`). Unquoted, a backslash (Windows paths) would be
/// dropped and an apostrophe would stop the launcher.
fn shell_quote(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._=:/@-".contains(&byte));
    if plain {
        return arg.to_string();
    }
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('"');
    for character in arg.chars() {
        if matches!(character, '"' | '\\' | '$' | '`') {
            quoted.push('\\');
        }
        quoted.push(character);
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(configuration: Value) -> Vec<(String, String)> {
        launch_env(&Some(configuration), None, None).unwrap()
    }

    fn label_text(label: &CodeLabel) -> String {
        label
            .spans
            .iter()
            .map(|span| match span {
                CodeLabelSpan::Literal(literal) => literal.text.clone(),
                CodeLabelSpan::CodeRange(_) => String::new(),
            })
            .collect()
    }

    #[test]
    fn completion_labels_show_package_and_type() {
        let class = completion_label(
            "List",
            Some(" (java.util)"),
            None,
            Some(CompletionKind::Interface),
        );
        assert_eq!(label_text(&class), "List (java.util)");
        assert_eq!((class.filter_range.start, class.filter_range.end), (0, 4));

        let method = completion_label(
            "findByEmail",
            Some("(String email)"),
            Some("Optional<Customer>"),
            Some(CompletionKind::Method),
        );
        assert_eq!(
            label_text(&method),
            "findByEmail(String email) Optional<Customer>"
        );

        let plain = completion_label("var", Some(""), Some(""), None);
        assert_eq!(label_text(&plain), "var");
    }

    #[test]
    fn eula_must_be_explicitly_accepted() {
        assert!(!is_eula_accepted(&None));
        assert!(!is_eula_accepted(&Some(json!({}))));
        assert!(!is_eula_accepted(&Some(json!({ "accept_eula": false }))));
        assert!(!is_eula_accepted(&Some(json!({ "accept_eula": "true" }))));
        assert!(!is_eula_accepted(&Some(
            json!({ "accept_eula": "cd82e6cdaf2790f1" })
        )));
        assert!(is_eula_accepted(&Some(json!({ "accept_eula": true }))));
    }

    #[test]
    fn jvm_args_lists_are_shell_quoted() {
        let env = launch_env(
            &Some(json!({
                "jvm_args": [r"-javaagent:C:\tools\agent.jar", "-Duser.name=O'Brien", "-Dx=\"$HOME\""]
            })),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            env,
            vec![(
                "IJ_JAVA_OPTIONS".into(),
                r#""-javaagent:C:\\tools\\agent.jar" "-Duser.name=O'Brien" "-Dx=\"\$HOME\"""#
                    .into()
            )]
        );
        assert_eq!(shell_quote("-Xmx4g"), "-Xmx4g");
        assert_eq!(shell_quote(""), "\"\"");
    }

    #[test]
    fn system_paths_are_per_worktree() {
        let parent = Path::new("/cache");
        assert_ne!(
            system_path_in(parent, "/p/one"),
            system_path_in(parent, "/p/two")
        );
        assert!(system_path_in(parent, "/p/one").starts_with(parent));
    }

    #[test]
    fn default_environment_is_empty() {
        assert!(env_of(json!({ "accept_eula": true })).is_empty());
    }

    #[test]
    fn settings_map_to_server_environment() {
        let env = launch_env(
            &Some(json!({
                "jvm_args": ["-Xmx4g", "-Dfoo=a b"],
                "license_server": "https://licenses.example",
            })),
            None,
            Some("/keys/idea.key".into()),
        )
        .unwrap();
        assert_eq!(
            env,
            vec![
                ("IJ_JAVA_OPTIONS".into(), "-Xmx4g \"-Dfoo=a b\"".into()),
                (
                    "INTELLIJ_SERVER_LICENSE_FILE".into(),
                    "/keys/idea.key".into()
                ),
                (
                    "JETBRAINS_LICENSE_SERVER".into(),
                    "https://licenses.example".into()
                ),
            ]
        );
    }

    #[test]
    fn jvm_args_extend_inherited_options() {
        let env = launch_env(
            &Some(json!({ "jvm_args": "-Xmx4g" })),
            Some("-Dproxy=1".to_string()),
            None,
        )
        .unwrap();
        assert_eq!(
            env,
            vec![("IJ_JAVA_OPTIONS".into(), "-Dproxy=1 -Xmx4g".into())]
        );

        let env = launch_env(&None, Some("-Dproxy=1".to_string()), None).unwrap();
        assert_eq!(env, vec![("IJ_JAVA_OPTIONS".into(), "-Dproxy=1".into())]);
    }

    #[test]
    fn privacy_choices_are_explicit_flags() {
        assert_eq!(privacy_args(&None).unwrap(), ["--data-sharing", "none"]);
        assert_eq!(
            privacy_args(&Some(
                json!({ "data_sharing": "anonymous", "region": "europe" })
            ))
            .unwrap(),
            ["--data-sharing", "anonymous", "--region", "europe"]
        );
        assert!(privacy_args(&Some(json!({ "region": "mars" }))).is_err());
        assert!(privacy_args(&Some(json!({ "data_sharing": "some" }))).is_err());
        assert!(privacy_args(&Some(json!({ "region": 42 }))).is_err());
        assert_eq!(
            privacy_args(&Some(json!({ "data_sharing": "test" }))).unwrap(),
            ["--data-sharing", "test"]
        );
    }

    #[test]
    fn rejects_malformed_launch_settings() {
        assert!(launch_env(&Some(json!({ "jvm_args": false })), None, None).is_err());
        assert!(launch_env(&Some(json!({ "license_server": 42 })), None, None).is_err());
        for key in ["intellij_server_path", "system_path", "license_file"] {
            assert!(
                setting_str(&Some(json!({ (key): false })), key)
                    .unwrap_err()
                    .contains(key)
            );
        }
    }

    #[test]
    fn ca_certificates_are_passed_as_separate_path_arguments() {
        let expand = |path: &str| expand_home(path.to_owned(), Os::Mac, || Some("/home/me".into()));
        assert!(ca_certificate_args(&None, expand).unwrap().is_empty());
        assert_eq!(
            ca_certificate_args(
                &Some(json!({ "ca_certificates": ["/ca/a.pem", "~/My CA/b.der"] })),
                expand,
            )
            .unwrap(),
            [
                "--ca-certificate",
                "/ca/a.pem",
                "--ca-certificate",
                "/home/me/My CA/b.der"
            ]
        );
        assert!(
            ca_certificate_args(&Some(json!({ "ca_certificates": "/ca/a.pem" })), expand).is_err()
        );
    }

    #[test]
    fn server_settings_become_initialization_options() {
        let options = initialization_options(
            Some(json!({
                "intellij.buildTool": "gradle",
                "intellij": {
                    "jdkForSymbolResolution": "/jdk",
                    "projects": [{ "root": "/p" }],
                    "completion": { "caseSensitivity": "all" },
                    "forkFromWorkspace": "/main"
                }
            })),
            None,
            "/p",
            Os::Linux,
        );
        assert_eq!(
            options,
            json!({
                "importInspectionProfile": true,
                "buildTools": { "file:///p": "gradle" },
                "defaultSdk": "/jdk",
                "projects": [{ "root": "/p" }],
                "completion": { "caseSensitivity": "all" },
                "fromWorkspace": "file:///main"
            })
        );
    }

    #[test]
    fn user_initialization_options_override_defaults() {
        assert_eq!(
            initialization_options(None, None, "/p", Os::Linux),
            json!({ "importInspectionProfile": true })
        );
        assert_eq!(
            initialization_options(
                Some(json!({ "intellij.buildTool": "maven" })),
                Some(json!({ "importInspectionProfile": false, "buildTools": {} })),
                "/p",
                Os::Linux,
            ),
            json!({ "importInspectionProfile": false, "buildTools": {} })
        );
    }
}
