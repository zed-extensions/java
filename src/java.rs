mod archive;
mod config;
mod debug_locator;
mod debugger;
mod downloadable;
mod gradle_ls;
mod gradle_ls_server;
mod integrity;
mod intellij;
mod intellij_config;
mod intellij_debug;
mod intellij_server;
mod jdk;
mod jdtls;
mod jdtls_server;
mod language_server;
mod lsp;
mod native_binary;
mod test_debugger;
mod test_support;
mod util;

use proxy_common::contract::{DebugTool, JavaServer};
use std::str::FromStr;

use zed_extension_api::{
    self as zed, CodeLabel, DebugAdapterBinary, DebugTaskDefinition, Extension, LanguageServerId,
    StartDebuggingRequestArguments, StartDebuggingRequestArgumentsRequest, TcpArgumentsTemplate,
    Worktree,
    lsp::{Completion, Symbol},
    register_extension,
    serde_json::{Value, json},
};

use crate::{
    gradle_ls_server::GradleLsServer, intellij_server::IntellijServer, jdtls_server::JdtlsServer,
    language_server::LanguageServer,
};

const DEBUG_ADAPTER_NAME: &str = "Java";

struct Java {
    jdtls_server: JdtlsServer,
    gradle_ls_server: GradleLsServer,
    intellij_server: IntellijServer,
}

impl Extension for Java {
    fn new() -> Self
    where
        Self: Sized,
    {
        Self {
            jdtls_server: JdtlsServer::new(),
            gradle_ls_server: GradleLsServer::new(),
            intellij_server: IntellijServer::new(),
        }
    }

    fn language_server_command(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> zed::Result<zed::Command> {
        match language_server_id.as_ref() {
            JdtlsServer::SERVER_ID => self.jdtls_server.command(language_server_id, worktree),
            GradleLsServer::SERVER_ID => {
                self.gradle_ls_server.command(language_server_id, worktree)
            }
            IntellijServer::SERVER_ID => self.intellij_server.command(language_server_id, worktree),
            id => Err(format!("Unknown language server: {id}")),
        }
    }

    fn language_server_initialization_options(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> zed::Result<Option<Value>> {
        match language_server_id.as_ref() {
            JdtlsServer::SERVER_ID => self
                .jdtls_server
                .initialization_options(language_server_id, worktree),
            GradleLsServer::SERVER_ID => self
                .gradle_ls_server
                .initialization_options(language_server_id, worktree),
            IntellijServer::SERVER_ID => self
                .intellij_server
                .initialization_options(language_server_id, worktree),
            _ => Ok(None),
        }
    }

    fn language_server_workspace_configuration(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> zed::Result<Option<Value>> {
        match language_server_id.as_ref() {
            JdtlsServer::SERVER_ID => self
                .jdtls_server
                .workspace_configuration(language_server_id, worktree),
            GradleLsServer::SERVER_ID => self
                .gradle_ls_server
                .workspace_configuration(language_server_id, worktree),
            IntellijServer::SERVER_ID => self
                .intellij_server
                .workspace_configuration(language_server_id, worktree),
            _ => Ok(None),
        }
    }

    fn label_for_completion(
        &self,
        language_server_id: &LanguageServerId,
        completion: Completion,
    ) -> Option<CodeLabel> {
        match language_server_id.as_ref() {
            JdtlsServer::SERVER_ID => self
                .jdtls_server
                .label_for_completion(language_server_id, completion),
            GradleLsServer::SERVER_ID => self
                .gradle_ls_server
                .label_for_completion(language_server_id, completion),
            IntellijServer::SERVER_ID => self
                .intellij_server
                .label_for_completion(language_server_id, completion),
            _ => None,
        }
    }

    fn label_for_symbol(
        &self,
        language_server_id: &LanguageServerId,
        symbol: Symbol,
    ) -> Option<CodeLabel> {
        match language_server_id.as_ref() {
            JdtlsServer::SERVER_ID => self
                .jdtls_server
                .label_for_symbol(language_server_id, symbol),
            GradleLsServer::SERVER_ID => self
                .gradle_ls_server
                .label_for_symbol(language_server_id, symbol),
            _ => None,
        }
    }

    fn get_dap_binary(
        &mut self,
        adapter_name: String,
        config: DebugTaskDefinition,
        _user_provided_debug_adapter_path: Option<String>,
        worktree: &Worktree,
    ) -> zed_extension_api::Result<DebugAdapterBinary, String> {
        if adapter_name != DEBUG_ADAPTER_NAME {
            return Err(format!("Unknown Java debug adapter: {adapter_name}"));
        }
        let workspace = worktree.root_path();
        let config = Value::from_str(&config.config)
            .map_err(|err| format!("Invalid JSON configuration: {err}"))?;
        let request = request_kind(&adapter_name, &config)?;
        let tool = config
            .get("tool")
            .map(|value| serde_json::from_value::<DebugTool>(value.clone()))
            .transpose()
            .map_err(|e| format!("Invalid Java debug tool: {e}"))?;
        if lsp::debug_server(&workspace, tool)? == JavaServer::Intellij {
            return intellij_dap_binary(config, request, workspace, tool.unwrap_or_default());
        }
        let debugger = self
            .jdtls_server
            .worktree_debugger(&workspace)
            .ok_or("JDTLS debugger plugin is not loaded for this worktree")?;
        let (configuration, connection) = self
            .jdtls_server
            .debugger
            .inject_config(
                worktree,
                config,
                self.jdtls_server.language_server_id.as_ref(),
                debugger.test_bundle_host.as_deref(),
            )
            .map_err(|err| format!("Failed to prepare debug session: {err}"))?;

        tcp_dap_binary(workspace, request, configuration, connection)
    }

    fn dap_request_kind(
        &mut self,
        adapter_name: String,
        config: Value,
    ) -> Result<StartDebuggingRequestArgumentsRequest, String> {
        if adapter_name != DEBUG_ADAPTER_NAME {
            return Err(format!(
                "Cannot create binary for adapter \"{adapter_name}\""
            ));
        }
        request_kind(&adapter_name, &config)
    }

    fn dap_locator_create_scenario(
        &mut self,
        _locator_name: String,
        build_task: zed::TaskTemplate,
        resolved_label: String,
        debug_adapter_name: String,
    ) -> Option<zed::DebugScenario> {
        debug_locator::create_scenario(build_task, resolved_label, &debug_adapter_name)
    }

    fn dap_config_to_scenario(
        &mut self,
        config: zed::DebugConfig,
    ) -> zed::Result<zed::DebugScenario, String> {
        if config.adapter != DEBUG_ADAPTER_NAME {
            return Err(format!("Unknown Java debug adapter: {}", config.adapter));
        }
        Ok(java_scenario(config))
    }
}

fn request_kind(
    adapter_name: &str,
    config: &Value,
) -> Result<StartDebuggingRequestArgumentsRequest, String> {
    match config.get("request") {
        Some(launch) if launch == "launch" => Ok(StartDebuggingRequestArgumentsRequest::Launch),
        Some(attach) if attach == "attach" => Ok(StartDebuggingRequestArgumentsRequest::Attach),
        Some(value) => Err(format!(
            "Unexpected value for `request` key in {adapter_name} debug adapter configuration: {value:?}"
        )),
        None => Err(format!(
            "Missing required `request` field in {adapter_name} debug adapter configuration"
        )),
    }
}

/// Zed connects to the IntelliJ proxy's relay for the selected launcher.
fn intellij_dap_binary(
    config: Value,
    request: StartDebuggingRequestArgumentsRequest,
    workspace: String,
    tool: DebugTool,
) -> zed::Result<DebugAdapterBinary, String> {
    let config = intellij_debug::resolve_gutter_test(config, &workspace)?;
    let configuration = intellij_debug::prepare_config(
        config,
        &workspace,
        tool,
        request,
        zed::current_platform().0,
    )?;
    let connection = intellij_debug::start_session(&workspace, tool)?;
    tcp_dap_binary(workspace, request, configuration.to_string(), connection)
}

/// A debug adapter Zed reaches over TCP (the language server hosts it), so
/// there is no process to start.
fn tcp_dap_binary(
    workspace: String,
    request: StartDebuggingRequestArgumentsRequest,
    configuration: String,
    connection: TcpArgumentsTemplate,
) -> zed::Result<DebugAdapterBinary, String> {
    Ok(DebugAdapterBinary {
        command: None,
        arguments: vec![],
        cwd: Some(workspace),
        envs: vec![],
        request_args: StartDebuggingRequestArguments {
            request,
            configuration,
        },
        connection: Some(zed::resolve_tcp_template(connection)?),
    })
}

/// Backend selection waits for get_dap_binary, where Zed supplies the worktree.
fn java_scenario(config: zed::DebugConfig) -> zed::DebugScenario {
    let (label, debug_config) = match config.request {
        zed::DebugRequest::Attach(attach) => {
            let attach = match attach.process_id {
                Some(pid) => json!({
                    "request": "attach", "processId": pid, "stopOnEntry": config.stop_on_entry
                }),
                None => json!({ "request": "attach", "hostName": "localhost", "port": 5005 }),
            };
            ("Attach to JVM".to_owned(), attach)
        }
        zed::DebugRequest::Launch(launch) => {
            let mut debug_config = json!({
                "request": "launch",
                "mainClass": launch.program,
                "args": launch.args,
                "env": launch.envs.into_iter().map(|(key, value)| (key, json!(value))).collect::<serde_json::Map<_, _>>(),
            });
            if let Some(cwd) = launch.cwd {
                debug_config["cwd"] = json!(cwd);
            }
            if let Some(stop) = config.stop_on_entry {
                debug_config["stopOnEntry"] = json!(stop);
            }
            (format!("Launch {}", launch.program), debug_config)
        }
    };
    zed::DebugScenario {
        adapter: config.adapter,
        build: None,
        tcp_connection: None,
        label: if config.label.is_empty() {
            label
        } else {
            config.label
        },
        config: debug_config.to_string(),
    }
}

register_extension!(Java);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_java_sessions_keep_the_attach_target_until_the_worktree_is_known() {
        for pid in [None, Some(123)] {
            let scenario = Java::new()
                .dap_config_to_scenario(zed::DebugConfig {
                    adapter: "Java".into(),
                    label: "Server".into(),
                    request: zed::DebugRequest::Attach(zed::AttachRequest { process_id: pid }),
                    stop_on_entry: Some(true),
                })
                .unwrap();
            assert_eq!(scenario.label, "Server");
            assert_eq!(scenario.adapter, "Java");
            assert!(scenario.tcp_connection.is_none());
            let config: Value = serde_json::from_str(&scenario.config).unwrap();
            let expected = match pid {
                Some(pid) => json!({ "request": "attach", "processId": pid, "stopOnEntry": true }),
                None => json!({ "request": "attach", "hostName": "localhost", "port": 5005 }),
            };
            assert_eq!(config, expected);
        }
    }
}
