use std::{
    fs::{self},
    path::Path,
};

use proxy_common::contract::{DebugTool, JavaServer, PROXY_ID, ProxyRequest};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use zed_extension_api::{
    self as zed,
    http_client::{HttpMethod, HttpRequest, fetch},
    serde_json::{self, Value},
};

/*
Each native proxy publishes its loopback port under the server-specific filename in `proxy/`.

This allows us to send LSP requests directly from the Java extension.
It's  a temporary workaround until `zed_extension_api`
provides the ability to send LSP requests directly.
 */

/// java-debug returns the module path first and the classpath second.
#[derive(Deserialize)]
pub struct ResolvedClassPath {
    pub module_paths: Vec<String>,
    pub class_paths: Vec<String>,
}

pub fn resolve_class_path(
    workspace: &str,
    args: Vec<Option<String>>,
) -> zed::Result<ResolvedClassPath> {
    execute_command(
        JavaServer::Jdtls,
        workspace,
        "vscode.java.resolveClasspath",
        Some(json!(args)),
    )
}

pub fn resolve_main_class(workspace: &str, args: Vec<String>) -> zed::Result<Vec<MainClassEntry>> {
    execute_command(
        JavaServer::Jdtls,
        workspace,
        "vscode.java.resolveMainClass",
        Some(json!(args)),
    )
}

/// Run `workspace/executeCommand` `command` on `server`'s proxy for
/// `workspace`; `arguments` is left out when `None`.
pub fn execute_command<T: DeserializeOwned>(
    server: JavaServer,
    workspace: &str,
    command: &str,
    arguments: Option<Value>,
) -> Result<T, String> {
    let mut params = json!({ "command": command });
    if let Some(arguments) = arguments {
        params["arguments"] = arguments;
    }
    request_to(server, workspace, "workspace/executeCommand", params)
}

/// Send a request to the JDTLS proxy of `workspace`.
pub fn request<T>(workspace: &str, method: &str, params: Value) -> Result<T, String>
where
    T: DeserializeOwned,
{
    request_to(JavaServer::Jdtls, workspace, method, params)
}

/// A crashed proxy can leave a registration behind. Ask the listener to identify itself.
pub fn debug_server(workspace: &str, tool: Option<DebugTool>) -> zed::Result<JavaServer> {
    let ports = Path::new("proxy");
    let intellij_registered = ports
        .join(JavaServer::Intellij.port_file_name(workspace))
        .is_file();
    select_debug_server(tool, |server| {
        let expected = server.port_file_name(workspace);
        if !intellij_registered {
            // Standalone JDTLS also works with proxies that predate the identity request.
            return server == JavaServer::Jdtls && ports.join(expected).is_file();
        }
        request_to::<String>(server, workspace, PROXY_ID, Value::Null)
            .is_ok_and(|id| id == expected)
    })
}

fn select_debug_server(
    tool: Option<DebugTool>,
    mut is_running: impl FnMut(JavaServer) -> bool,
) -> zed::Result<JavaServer> {
    if tool.is_none() && is_running(JavaServer::Jdtls) {
        return Ok(JavaServer::Jdtls);
    }
    if is_running(JavaServer::Intellij) {
        return Ok(JavaServer::Intellij);
    }
    Err(match tool {
        Some(_) => "The selected debug tool requires IntelliJ to be running for this worktree.",
        None => "Start JDTLS or IntelliJ for this worktree before debugging.",
    }
    .into())
}

/// Send a request to the given server's proxy for `workspace`.
pub fn request_to<T>(
    server: JavaServer,
    workspace: &str,
    method: &str,
    params: Value,
) -> Result<T, String>
where
    T: DeserializeOwned,
{
    let port = {
        let filename = server.port_file_name(workspace);

        let port_path = Path::new("proxy").join(filename);

        if !fs::metadata(&port_path).is_ok_and(|file| file.is_file()) {
            return Err(format!(
                "Failed to find lsp port file: is the {server:?} language server running for this worktree?"
            ));
        }

        fs::read_to_string(port_path)
            .map_err(|err| format!("Failed to read LSP proxy port from file: {err}"))?
            .parse::<u16>()
            .map_err(|err| format!("Failed to parse LSP proxy port (file corrupted): {err}"))?
    };

    let body = ProxyRequest {
        method: method.to_owned(),
        params,
    };

    let res = fetch(
        &HttpRequest::builder()
            .method(HttpMethod::Post)
            .url(format!("http://localhost:{port}"))
            .body(serde_json::to_string(&body).map_err(|err| err.to_string())?)
            .build()?,
    )
    .map_err(|err| format!("Failed to send request to LSP proxy: {err}"))?;

    let data: LspResponse<T> = serde_json::from_slice(&res.body)
        .map_err(|err| format!("Failed to parse response from LSP proxy: {err}"))?;

    match data {
        LspResponse::Success { result } => Ok(result),
        LspResponse::Error { error } => {
            Err(format!("{} {} {}", error.code, error.message, error.data))
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub enum LspResponse<T> {
    Success { result: T },
    Error { error: LspError },
}

#[derive(Serialize, Deserialize)]
pub struct LspError {
    code: i64,
    message: String,
    #[serde(default)]
    data: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MainClassEntry {
    pub main_class: String,
    pub project_name: String,
    pub file_path: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_java_sessions_prefer_a_live_jdtls_for_that_worktree() {
        let preferred = select_debug_server(None, |server| {
            assert_eq!(server, JavaServer::Jdtls, "a live JDTLS ends the search");
            true
        });
        assert_eq!(preferred.unwrap(), JavaServer::Jdtls);
        assert_eq!(
            select_debug_server(None, |s| s == JavaServer::Intellij).unwrap(),
            JavaServer::Intellij
        );
        assert!(select_debug_server(None, |_| false).is_err());
        for tool in [DebugTool::Java, DebugTool::Gradle, DebugTool::Bazel] {
            assert_eq!(
                select_debug_server(Some(tool), |_| true).unwrap(),
                JavaServer::Intellij
            );
            assert!(select_debug_server(Some(tool), |s| s == JavaServer::Jdtls).is_err());
        }
    }

    #[test]
    fn error_response_without_data_defaults_to_null() {
        let response: LspResponse<Vec<MainClassEntry>> = serde_json::from_str(
            r#"{
                "jsonrpc": "2.0",
                "id": "proxy-http-1",
                "error": {
                    "code": -32601,
                    "message": "No delegateCommandHandler for vscode.java.resolveMainClass"
                }
            }"#,
        )
        .expect("an LSP error response may omit data");

        let LspResponse::Error { error } = response else {
            panic!("expected an LSP error response");
        };
        assert_eq!(error.data, Value::Null);
        assert_eq!(error.code, -32601);
        assert_eq!(
            error.message,
            "No delegateCommandHandler for vscode.java.resolveMainClass"
        );
    }
}
