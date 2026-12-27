mod dap_relay;
mod import_log;
mod library_sources;
mod navigation_links;

use java_proxy::{
    http::Channel,
    navigation_cache::{self, Foreign},
    Backend, Routers,
};
use proxy_common::{
    contains_subslice,
    contract::{
        IntellijDebugSession, JavaServer, ProxyRequest, DECOMPILED_DIR, INTELLIJ_ACCEPT_EULA,
        LIBRARY_SOURCES_DIR, START_INTELLIJ_DEBUG,
    },
    encode_lsp, parse_lsp_content, raw_has_id,
    window::WindowMessage,
    AsyncLspReader, FrameWriter, PendingResponses,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{fs, io, path::Path, sync::Arc};
use tokio::{
    io::AsyncRead,
    process::Command,
    task::{spawn_blocking, JoinSet},
};

const LIBRARY_WORKERS: usize = 2;
fn main() {
    java_proxy::run::<Intellij>();
}

struct Intellij;
impl Backend for Intellij {
    const SERVER: JavaServer = JavaServer::Intellij;
    fn add_server_args(cmd: &mut Command, launcher: &Path, args: &[String]) -> io::Result<()> {
        let args = match args {
            [flag, rest @ ..] if flag == INTELLIJ_ACCEPT_EULA => {
                let root = launcher.parent().and_then(Path::parent).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Expected an IntelliJ launcher under <install>/bin",
                    )
                })?;
                let eula = root.join("EULA.txt");
                let bytes = fs::read(&eula).map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        format!("Cannot read {}: {error}", eula.display()),
                    )
                })?;
                let digest = format!("{:x}", Sha256::digest(bytes));
                cmd.args(["--eula", &digest[..16]]);
                rest
            }
            _ => args,
        };
        cmd.args(args);
        Ok(())
    }

    fn start(
        writer: FrameWriter,
        reader: tokio::process::ChildStdout,
        output: FrameWriter,
        pending: Arc<PendingResponses>,
        _: String,
    ) -> Routers {
        library_sources::init_cache_root();
        Routers {
            input: Box::pin(run_input(tokio::io::stdin(), writer, output.clone())),
            output: tokio::spawn(run_output(reader, output, pending)),
            shutdown: Box::pin(std::future::ready(())),
        }
    }
    async fn request(channel: Channel, request: ProxyRequest) -> Value {
        if request.method != START_INTELLIJ_DEBUG {
            return channel.request(request).await;
        }
        let session: IntellijDebugSession = match serde_json::from_value(request.params) {
            Ok(session) => session,
            Err(error) => {
                return serde_json::json!({
                    "error": { "code": -32602, "message": error.to_string() }
                })
            }
        };
        let params = serde_json::json!({
            "command": "start_debug_server", "arguments": [session.workspace_uri]
        });
        let mut response = channel
            .request(ProxyRequest {
                method: "workspace/executeCommand".into(),
                params: params.clone(),
            })
            .await;
        if let Some(adapter_port) = result_port(&response) {
            let reopen = move || {
                let channel = channel.clone();
                let request = ProxyRequest {
                    method: "workspace/executeCommand".into(),
                    params: params.clone(),
                };
                async move {
                    let reply = channel.request(request).await;
                    result_port(&reply).ok_or_else(|| {
                        io::Error::other(format!("start_debug_server: {}", reply["error"]))
                    })
                }
            };
            match dap_relay::start(adapter_port, session.tool, reopen).await {
                Ok(port) => response["result"] = port.into(),
                Err(error) => {
                    return serde_json::json!({
                        "error": { "code": -32603, "message": format!("Cannot start the IntelliJ debug relay: {error}") }
                    })
                }
            }
        }
        response
    }
}

fn result_port(response: &Value) -> Option<u16> {
    response["result"]
        .as_u64()
        .and_then(|port| u16::try_from(port).ok())
        .filter(|&port| port != 0)
}

async fn run_input(reader: impl AsyncRead + Unpin, writer: FrameWriter, output: FrameWriter) {
    let mut reader = AsyncLspReader::new(reader);
    while let Ok(Some(raw)) = reader.read_message().await {
        let route = if contains_subslice(&raw, LIBRARY_SOURCES_DIR.as_bytes()) {
            spawn_blocking(move || route_intellij_input(raw))
                .await
                .expect("library URI restoration panicked")
        } else {
            route_intellij_input(raw)
        };
        let sent = match route {
            IntellijInput::Forward(raw) => writer.write(raw).await,
            IntellijInput::Respond(response) => output.send_value(&response).await,
            IntellijInput::Drop => continue,
        };
        if sent.is_err() {
            break;
        }
    }
}

async fn run_output(
    reader: impl AsyncRead + Unpin,
    output: FrameWriter,
    pending: Arc<PendingResponses>,
) {
    let mut reader = AsyncLspReader::new(reader);
    let mut jobs = JoinSet::new();
    while let Ok(Some(raw)) = reader.read_message().await {
        if let Some(message) = import_log_message(&raw) {
            if output.send_value(&message).await.is_err() {
                break;
            }
            continue;
        }
        let has_jar = contains_subslice(&raw, b"\"jar:");
        let has_link = navigation_links::may_contain_links(&raw);
        if has_jar || has_link || (pending.has_owned_ids() && raw_has_id(&raw)) {
            if let Some(message) = parse_lsp_content(&raw) {
                if pending.route(&message) {
                    continue;
                }
                if let Some(root) = library_sources::cache_root().filter(|_| has_jar || has_link) {
                    // Responses are correlated by ID; server requests and notifications stay ordered.
                    let is_response =
                        message.get("id").is_some() && message.get("method").is_none();
                    while jobs.try_join_next().is_some() {}
                    if jobs.len() == LIBRARY_WORKERS {
                        jobs.join_next().await;
                    }
                    let work =
                        rewrite_output(raw, message, has_jar, has_link, root, output.clone());
                    if is_response {
                        jobs.spawn(work);
                    } else if work.await.is_err() {
                        break;
                    }
                    continue;
                }
            }
        }
        if output.send_raw(raw).await.is_err() {
            break;
        }
    }
    jobs.join_all().await;
}

/// What the editor gets in place of `raw` when it is a line of the server's
/// import log.
fn import_log_message(raw: &[u8]) -> Option<WindowMessage<String>> {
    if !import_log::may_concern(raw) {
        return None;
    }
    import_log::translate(&parse_lsp_content(raw)?)
}

async fn rewrite_output(
    raw: Vec<u8>,
    mut message: Value,
    has_jar: bool,
    has_link: bool,
    root: &'static Path,
    output: FrameWriter,
) -> io::Result<()> {
    let frame = spawn_blocking(move || {
        let sources = has_jar && library_sources::materialize_in(&mut message, root);
        let links = has_link && navigation_links::rewrite_in(&mut message, root);
        if sources || links {
            encode_lsp(&message).into_bytes()
        } else {
            raw
        }
    })
    .await?;
    output.send_raw(frame).await
}

#[derive(Debug, PartialEq)]
enum IntellijInput {
    Forward(Vec<u8>),
    /// Answer the editor directly; the server never sees the request.
    Respond(Value),
    Drop,
}

/// Editor → server: map extracted library files back to their `jar:` URIs
/// (edits included, so the server's view of the document matches the
/// editor's), and keep JDTLS's decompiled classes, which this server never
/// opened, away from it. Everything else passes through untouched.
fn route_intellij_input(raw: Vec<u8>) -> IntellijInput {
    let has_library_file = contains_subslice(&raw, LIBRARY_SOURCES_DIR.as_bytes());
    let has_decompiled_file = contains_subslice(&raw, DECOMPILED_DIR.as_bytes());
    if !has_library_file && !has_decompiled_file {
        return IntellijInput::Forward(raw);
    }
    let Some(mut message) = parse_lsp_content(&raw) else {
        return IntellijInput::Forward(raw);
    };
    // JDTLS's decompiled classes may be attached to this server too.
    if has_decompiled_file {
        match navigation_cache::route_foreign(&message, DECOMPILED_DIR) {
            Some(Foreign::Drop) => return IntellijInput::Drop,
            Some(Foreign::Respond(response)) => return IntellijInput::Respond(response),
            None => {}
        }
    }
    // Workspace roots are never library files; leave them alone.
    if matches!(
        message.get("method").and_then(Value::as_str),
        Some("initialize" | "workspace/didChangeWorkspaceFolders")
    ) {
        return IntellijInput::Forward(raw);
    }
    let restored = has_library_file
        && library_sources::cache_root()
            .is_some_and(|root| library_sources::restore_in(&mut message, root));
    if restored {
        IntellijInput::Forward(encode_lsp(&message).into_bytes())
    } else {
        IntellijInput::Forward(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accepted_agreement_comes_from_the_launchers_installation() {
        let install = tempfile::tempdir().unwrap();
        let launcher = install.path().join("bin/intellij-server");
        let eula = install.path().join("EULA.txt");
        let args = [INTELLIJ_ACCEPT_EULA.to_owned(), "--stdio".to_owned()];
        let mut cmd = Command::new(&launcher);
        let error = Intellij::add_server_args(&mut cmd, &launcher, &args).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains(&eula.display().to_string()));
        for (bytes, hash) in [("abc", "ba7816bf8f01cfea"), ("abcd", "88d4266fd4e6338d")] {
            fs::write(&eula, bytes).unwrap();
            let mut cmd = Command::new(&launcher);
            Intellij::add_server_args(&mut cmd, &launcher, &args).unwrap();
            assert_eq!(
                cmd.as_std().get_args().collect::<Vec<_>>(),
                ["--eula", hash, "--stdio"]
            );
        }
    }

    fn frame(message: &Value) -> Vec<u8> {
        encode_lsp(message).into_bytes()
    }

    #[tokio::test]
    async fn the_import_log_reaches_the_editor_as_log_messages() {
        let (to_editor, editor) = tokio::io::duplex(1 << 16);
        let (output, _output_task) = FrameWriter::start(to_editor);
        let mut editor = AsyncLspReader::new(editor);
        let import_log = json!({
            "jsonrpc": "2.0",
            "method": "intellij/importLog",
            "params": { "message": "[INFO] Scanning for projects...", "type": 3 }
        });
        let hover = json!({ "jsonrpc": "2.0", "id": 7, "result": null });
        let from_server = [frame(&import_log), frame(&hover)].concat();

        run_output(&from_server[..], output, Arc::new(PendingResponses::new())).await;

        let mut received = Vec::new();
        for _ in 0..2 {
            let raw = editor.read_message().await.unwrap().unwrap();
            received.push(parse_lsp_content(&raw).unwrap());
        }
        assert_eq!(received[0]["method"], "window/logMessage");
        assert_eq!(
            received[0]["params"]["message"],
            "[import] [INFO] Scanning for projects..."
        );
        assert_eq!(received[1], hover);
    }

    #[test]
    fn intellij_server_never_sees_jdtls_decompiled_sources() {
        let uri =
            proxy_common::test_util::cached_document_uri(proxy_common::contract::DECOMPILED_DIR);
        let did_open = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri } }
        });
        assert_eq!(route_intellij_input(frame(&did_open)), IntellijInput::Drop);

        let definition = json!({
            "jsonrpc": "2.0",
            "id": "d-1",
            "method": "textDocument/definition",
            "params": { "textDocument": { "uri": uri }, "position": { "line": 1, "character": 2 } }
        });
        assert_eq!(
            route_intellij_input(frame(&definition)),
            IntellijInput::Respond(json!({ "jsonrpc": "2.0", "id": "d-1", "result": null }))
        );

        let project_hover = json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "textDocument/hover",
            "params": { "textDocument": { "uri": "file:///p/A.java" } }
        });
        assert_eq!(
            route_intellij_input(frame(&project_hover)),
            IntellijInput::Forward(frame(&project_hover))
        );
    }
}
