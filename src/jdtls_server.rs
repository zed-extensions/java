use std::{collections::HashMap, env, path::PathBuf};

use proxy_common::contract;
use zed_extension_api::{
    self as zed, CodeLabel, CodeLabelSpan, LanguageServerId, Worktree,
    lsp::{Completion, CompletionKind, Symbol, SymbolKind},
    serde_json::{Value, json},
};

use crate::{
    config::{get_java_home, is_lombok_enabled, jdtls_path_setting, lsp_initialization_options},
    debugger::Debugger,
    downloadable::Downloadable,
    jdk::Jdk,
    jdtls::{
        Jdtls, Lombok, append_jdtls_data_args, build_jdtls_launch_args,
        get_configured_jdtls_data_path, get_default_jdtls_data_path, get_jdtls_launcher_from_path,
        jdtls_heap_args, jdtls_java_executable,
    },
    language_server::LanguageServer,
    native_binary::NativeBinary,
    util::{path_to_file_uri, path_to_string, refuse_cache_worktree},
};

pub struct JdtlsServer {
    pub jdtls: Jdtls,
    pub lombok: Lombok,
    pub proxy: NativeBinary,
    pub jdk: Jdk,
    pub debugger: Debugger,
    pub language_server_id: Option<LanguageServerId>,
    debug_workspaces: HashMap<String, WorktreeDebugger>,
}

pub struct WorktreeDebugger {
    plugin: PathBuf,
    pub test_bundle_host: Option<PathBuf>,
}

impl JdtlsServer {
    pub fn new() -> Self {
        Self {
            jdtls: Jdtls,
            lombok: Lombok,
            proxy: NativeBinary::JDTLS_PROXY,
            jdk: Jdk,
            debugger: Debugger,
            language_server_id: None,
            debug_workspaces: HashMap::new(),
        }
    }

    pub fn worktree_debugger(&self, workspace: &str) -> Option<&WorktreeDebugger> {
        self.debug_workspaces.get(workspace)
    }

    fn register_debugger(
        &mut self,
        workspace: String,
        plugin: zed::Result<PathBuf>,
        host: Option<PathBuf>,
    ) {
        match plugin {
            Ok(plugin) => {
                self.debug_workspaces.insert(
                    workspace,
                    WorktreeDebugger {
                        plugin,
                        test_bundle_host: host,
                    },
                );
            }
            Err(error) => {
                self.debug_workspaces.remove(&workspace);
                println!("Failed to resolve debugger for {workspace}: {error}");
            }
        }
    }
}

impl LanguageServer for JdtlsServer {
    const SERVER_ID: &'static str = "jdtls";

    fn command(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> zed::Result<zed::Command> {
        // Its proxy keeps IntelliJ library sources from JDTLS anyway.
        refuse_cache_worktree(worktree, &[contract::LIBRARY_SOURCES_DIR], "JDTLS")?;

        let current_dir =
            env::current_dir().map_err(|err| format!("Failed to get current directory: {err}"))?;

        let configuration = self.workspace_configuration(language_server_id, worktree)?;
        let configured_data_path = get_configured_jdtls_data_path(&configuration, worktree)
            .and_then(|path| path.map(path_to_string).transpose())
            .map_err(|err| format!("Failed to determine JDTLS data path: {err}"))?;

        let mut env = Vec::new();

        if let Some(java_home) = get_java_home(&configuration, worktree) {
            env.push(("JAVA_HOME".to_string(), java_home));
        }

        let mut args = vec![path_to_string(current_dir)?];
        let path_setting = |key| jdtls_path_setting(&configuration, worktree, key);
        let custom_proxy = path_setting("lsp_proxy_path")?;
        let lombok_enabled = is_lombok_enabled(&configuration);
        let custom_lombok = if lombok_enabled {
            path_setting("lombok_jar")?
        } else {
            None
        };
        let lombok_arg = || -> zed::Result<Option<String>> {
            if !lombok_enabled {
                return Ok(None);
            }
            let path = match custom_lombok {
                Some(path) => path,
                None => path_to_string(
                    self.lombok
                        .get_or_download(language_server_id, &configuration, worktree)
                        .map_err(|err| format!("Failed to get Lombok jar path: {err}"))?,
                )?,
            };
            Ok(Some(format!("-javaagent:{path}")))
        };

        let configured_launcher =
            path_setting("jdtls_launcher")?.or_else(|| get_jdtls_launcher_from_path(worktree));
        let test_bundle_host = if let Some(launcher) = configured_launcher {
            let host = path_setting("jdtls_home")?.map(PathBuf::from);
            args.push(launcher);
            if let Some(arg) = lombok_arg()? {
                args.push(format!("--jvm-arg={arg}"));
            }
            if let Some(data_path) = configured_data_path {
                append_jdtls_data_args(&mut args, data_path);
            }
            host
        } else {
            let data_path = match configured_data_path {
                Some(data_path) => data_path,
                None => path_to_string(
                    get_default_jdtls_data_path(worktree)
                        .map_err(|err| format!("Failed to determine JDTLS data path: {err}"))?,
                )?,
            };
            let mut jvm_args = jdtls_heap_args(&configuration)?;
            let java =
                jdtls_java_executable(&configuration, worktree, language_server_id, &mut self.jdk)?;
            jvm_args.extend(lombok_arg()?);
            let jdtls_path = self
                .jdtls
                .get_or_download(language_server_id, &configuration, worktree)
                .map_err(|err| format!("Failed to get JDTLS binary path: {err}"))?;
            args.extend(
                build_jdtls_launch_args(&jdtls_path, data_path, java, jvm_args)
                    .map_err(|err| format!("Failed to build JDTLS launch arguments: {err}"))?,
            );
            Some(jdtls_path)
        };

        let proxy_path = self
            .proxy
            .binary_path(custom_proxy, language_server_id)
            .map_err(|err| format!("Failed to get proxy binary path: {err}"))?;

        let plugin = self
            .debugger
            .get_or_download(language_server_id, &configuration, worktree);
        self.register_debugger(worktree.root_path(), plugin, test_bundle_host);
        self.language_server_id = Some(language_server_id.clone());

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
        let mut options = lsp_initialization_options(language_server_id, worktree)?;

        let options_obj = options
            .as_object_mut()
            .ok_or_else(|| "initialization_options is not a JSON object".to_string())?;
        if !options_obj.contains_key("workspaceFolders") {
            let uri = path_to_file_uri(&worktree.root_path());
            options_obj.insert("workspaceFolders".to_string(), json!([uri]));
        }

        let caps = options_obj
            .entry("extendedClientCapabilities")
            .or_insert_with(|| json!({}));
        let caps_obj = caps
            .as_object_mut()
            .ok_or_else(|| "extendedClientCapabilities is not a JSON object".to_string())?;
        caps_obj
            .entry("classFileContentsSupport")
            .or_insert(json!(true));
        caps_obj
            .entry("resolveAdditionalTextEditsSupport")
            .or_insert(json!(true));

        if let Some(debugger) = self.worktree_debugger(&worktree.root_path()) {
            Debugger::inject_plugin_into_options(&debugger.plugin, &mut options)
                .map_err(|err| format!("Failed to inject debugger plugin into options: {err}"))?;
        }

        Ok(Some(options))
    }

    fn label_for_completion(
        &self,
        _language_server_id: &LanguageServerId,
        completion: Completion,
    ) -> Option<CodeLabel> {
        completion.kind.and_then(|kind| match kind {
            CompletionKind::Field | CompletionKind::Constant => {
                let modifiers = match kind {
                    CompletionKind::Field => "",
                    CompletionKind::Constant => "static final ",
                    _ => return None,
                };
                let property_type = completion.detail.as_ref().and_then(|detail| {
                    detail
                        .split_once(" : ")
                        .map(|(_, property_type)| format!("{property_type} "))
                })?;
                let semicolon = ";";
                let code = format!("{modifiers}{property_type}{}{semicolon}", completion.label);

                Some(CodeLabel {
                    spans: vec![
                        CodeLabelSpan::code_range(
                            modifiers.len() + property_type.len()..code.len() - semicolon.len(),
                        ),
                        CodeLabelSpan::literal(" : ", None),
                        CodeLabelSpan::code_range(
                            modifiers.len()..modifiers.len() + property_type.len(),
                        ),
                    ],
                    code,
                    filter_range: (0..completion.label.len()).into(),
                })
            }
            CompletionKind::Method => {
                let detail = completion.detail?;
                let (left, return_type) = detail
                    .split_once(" : ")
                    .map(|(left, return_type)| (left, format!("{return_type} ")))
                    .unwrap_or((&detail, "void".to_string()));
                let parameters = left
                    .find('(')
                    .map(|parameters_start| &left[parameters_start..]);
                let name_and_parameters =
                    format!("{}{}", completion.label, parameters.unwrap_or("()"));
                let braces = " {}";
                let code = format!("{return_type}{name_and_parameters}{braces}");
                let mut spans = vec![CodeLabelSpan::code_range(
                    return_type.len()..code.len() - braces.len(),
                )];

                if parameters.is_some() {
                    spans.push(CodeLabelSpan::literal(" : ", None));
                    spans.push(CodeLabelSpan::code_range(0..return_type.len()));
                } else {
                    spans.push(CodeLabelSpan::literal(" - ", None));
                    spans.push(CodeLabelSpan::literal(detail, None));
                }

                Some(CodeLabel {
                    spans,
                    code,
                    filter_range: (0..completion.label.len()).into(),
                })
            }
            CompletionKind::Class | CompletionKind::Interface | CompletionKind::Enum => {
                let keyword = match kind {
                    CompletionKind::Class => "class ",
                    CompletionKind::Interface => "interface ",
                    CompletionKind::Enum => "enum ",
                    _ => return None,
                };
                let braces = " {}";
                let code = format!("{keyword}{}{braces}", completion.label);
                let namespace = completion.detail.and_then(|detail| {
                    if detail.len() > completion.label.len() {
                        let prefix_len = detail.len() - completion.label.len() - 1;
                        Some(detail[..prefix_len].to_string())
                    } else {
                        None
                    }
                });
                let mut spans = vec![CodeLabelSpan::code_range(
                    keyword.len()..code.len() - braces.len(),
                )];

                if let Some(namespace) = namespace {
                    spans.push(CodeLabelSpan::literal(format!(" ({namespace})"), None));
                }

                Some(CodeLabel {
                    spans,
                    code,
                    filter_range: (0..completion.label.len()).into(),
                })
            }
            CompletionKind::Snippet => Some(CodeLabel {
                code: String::new(),
                spans: vec![CodeLabelSpan::literal(
                    format!("{} - {}", completion.label, completion.detail?),
                    None,
                )],
                filter_range: (0..completion.label.len()).into(),
            }),
            CompletionKind::Keyword | CompletionKind::Variable => Some(CodeLabel {
                spans: vec![CodeLabelSpan::code_range(0..completion.label.len())],
                filter_range: (0..completion.label.len()).into(),
                code: completion.label,
            }),
            CompletionKind::Constructor => {
                let detail = completion.detail?;
                let parameters = &detail[detail.find('(')?..];
                let braces = " {}";
                let code = format!("{}{parameters}{braces}", completion.label);

                Some(CodeLabel {
                    spans: vec![CodeLabelSpan::code_range(0..code.len() - braces.len())],
                    code,
                    filter_range: (0..completion.label.len()).into(),
                })
            }
            _ => None,
        })
    }

    fn label_for_symbol(
        &self,
        _language_server_id: &LanguageServerId,
        symbol: Symbol,
    ) -> Option<CodeLabel> {
        let name = &symbol.name;

        match symbol.kind {
            SymbolKind::Class | SymbolKind::Interface | SymbolKind::Enum => {
                let keyword = match symbol.kind {
                    SymbolKind::Class => "class ",
                    SymbolKind::Interface => "interface ",
                    SymbolKind::Enum => "enum ",
                    _ => return None,
                };
                let code = format!("{keyword}{name} {{}}");

                Some(CodeLabel {
                    spans: vec![CodeLabelSpan::code_range(0..keyword.len() + name.len())],
                    filter_range: (keyword.len()..keyword.len() + name.len()).into(),
                    code,
                })
            }
            SymbolKind::Method | SymbolKind::Function => {
                let method_name = name.split('(').next().unwrap_or(name);
                let after_name = &name[method_name.len()..];

                let (params, return_type) = if let Some((p, r)) = after_name.split_once(" : ") {
                    (p, Some(r))
                } else {
                    (after_name, None)
                };

                let ret = return_type.unwrap_or("void");
                let class_open = "class _ { ";
                let code = format!("{class_open}{ret} {method_name}() {{}} }}");

                let ret_start = class_open.len();
                let name_start = ret_start + ret.len() + 1;

                let mut spans = vec![
                    CodeLabelSpan::code_range(ret_start..ret_start + ret.len()),
                    CodeLabelSpan::literal(" ".to_string(), None),
                    CodeLabelSpan::code_range(name_start..name_start + method_name.len()),
                ];
                if !params.is_empty() {
                    spans.push(CodeLabelSpan::literal(params.to_string(), None));
                }

                let type_prefix_len = ret.len() + 1;
                let filter_end = type_prefix_len + method_name.len() + params.len();
                Some(CodeLabel {
                    spans,
                    filter_range: (type_prefix_len..filter_end).into(),
                    code,
                })
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod worktree_debugger_tests {
    use super::*;

    #[test]
    fn worktrees_select_and_clear_bundles_independently() {
        let mut server = JdtlsServer::new();
        for (workspace, jar) in [("/a", "a.jar"), ("/b", "b.jar")] {
            server.register_debugger(workspace.into(), Ok(jar.into()), Some(workspace.into()));
        }
        for (workspace, jar) in [("/a", "a.jar"), ("/b", "b.jar")] {
            let bundle = server.worktree_debugger(workspace).unwrap();
            assert_eq!(bundle.plugin, PathBuf::from(jar));
            assert_eq!(
                bundle.test_bundle_host.as_deref(),
                Some(std::path::Path::new(workspace))
            );
        }
        server.register_debugger("/b".into(), Err("unavailable".into()), None);
        assert!(server.worktree_debugger("/b").is_none());
        assert_eq!(
            server.worktree_debugger("/a").unwrap().plugin,
            PathBuf::from("a.jar")
        );
    }
}
