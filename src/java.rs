mod config;
mod debug_locator;
mod debugger;
mod downloadable;
mod gradle_ls;
mod gradle_ls_server;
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
        if intellij_debug::is_intellij_adapter(&adapter_name) {
            return intellij_dap_binary(&adapter_name, config, worktree);
        }

        if self.jdtls_server.debugger.plugin_path().is_none() {
            return Err("Debugger plugin is not loaded".to_string());
        }

        if adapter_name != DEBUG_ADAPTER_NAME {
            return Err(format!(
                "Cannot create binary for adapter \"{adapter_name}\""
            ));
        }

        let workspace = worktree.root_path();
        let request = self
            .dap_request_kind(
                adapter_name,
                Value::from_str(config.config.as_str())
                    .map_err(|err| format!("Invalid JSON configuration: {err}"))?,
            )
            .map_err(|err| format!("Failed to determine debug request kind: {err}"))?;
        let (configuration, connection) = self
            .jdtls_server
            .debugger
            .inject_config(
                worktree,
                config.config,
                self.jdtls_server.language_server_id.as_ref(),
                self.jdtls_server.test_bundle_host(&workspace),
            )
            .map_err(|err| format!("Failed to prepare debug session: {err}"))?;

        tcp_dap_binary(workspace, request, configuration, connection)
    }

    fn dap_request_kind(
        &mut self,
        adapter_name: String,
        config: Value,
    ) -> Result<StartDebuggingRequestArgumentsRequest, String> {
        if adapter_name != DEBUG_ADAPTER_NAME && !intellij_debug::is_intellij_adapter(&adapter_name)
        {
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
        if intellij_debug::is_intellij_adapter(&config.adapter) {
            return Ok(intellij_scenario(config));
        }

        if self.jdtls_server.debugger.plugin_path().is_none() {
            return Err("Debugger plugin is not loaded".to_string());
        }

        let workspace = self
            .jdtls_server
            .cached_workspace
            .as_deref()
            .ok_or("LSP workspace not initialized yet")?;

        match config.request {
            zed::DebugRequest::Attach(attach) => {
                let debug_config = if let Some(process_id) = attach.process_id {
                    json!({
                        "request": "attach",
                        "processId": process_id,
                        "stopOnEntry": config.stop_on_entry
                    })
                } else {
                    json!({
                        "request": "attach",
                        "hostName": "localhost",
                        "port": 5005,
                    })
                };

                Ok(zed::DebugScenario {
                    adapter: config.adapter,
                    build: None,
                    tcp_connection: Some(
                        self.jdtls_server
                            .debugger
                            .start_session(workspace)
                            .map_err(|err| format!("Failed to start debug session: {err}"))?,
                    ),
                    label: "Attach to Java process".to_string(),
                    config: debug_config.to_string(),
                })
            }

            zed::DebugRequest::Launch(_launch) => {
                Err("Java Extension doesn't support launching".to_string())
            }
        }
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

/// Debug through the IntelliJ server's built-in DAP server: no extra process,
/// Zed connects to the port `start_debug_server` returns.
fn intellij_dap_binary(
    adapter: &str,
    config: DebugTaskDefinition,
    worktree: &Worktree,
) -> zed::Result<DebugAdapterBinary, String> {
    let workspace = worktree.root_path();
    let config = Value::from_str(&config.config)
        .map_err(|err| format!("Invalid JSON configuration: {err}"))?;
    let request = request_kind(adapter, &config)?;
    let config = intellij_debug::resolve_gutter_test(config, &workspace)?;
    let configuration = intellij_debug::prepare_config(
        config,
        &workspace,
        adapter,
        request,
        zed::current_platform().0,
    )?;
    let connection = intellij_debug::start_session(&workspace)?;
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

/// Scenario from Zed's "new session" form. The IntelliJ debugger attaches by
/// JDWP port (not process id) and launches by main class (`program`).
fn intellij_scenario(config: zed::DebugConfig) -> zed::DebugScenario {
    let (label, debug_config) = match config.request {
        zed::DebugRequest::Attach(_) => (
            "Attach to JVM (localhost:5005)".to_string(),
            json!({ "request": "attach", "hostName": "localhost", "port": 5005 }),
        ),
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
            (format!("Launch {}", launch.program), debug_config)
        }
    };
    zed::DebugScenario {
        adapter: config.adapter,
        build: None,
        tcp_connection: None,
        label,
        config: debug_config.to_string(),
    }
}

register_extension!(Java);
