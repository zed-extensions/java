use proxy_common::{FrameWriter, PendingResponses};
use serde::Deserialize;
use serde_json::Value;
use std::{io, sync::Arc, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::{net::TcpListener, task::JoinSet};

const MAX_HTTP_HANDLERS: usize = 64;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const BUILD_TIMEOUT: Duration = Duration::from_secs(300);
const RESPONSE_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Deserialize)]
struct HttpBody {
    method: String,
    params: Value,
}

impl HttpBody {
    fn timeout(&self) -> Duration {
        if self.method == "workspace/executeCommand"
            && self.params["command"] == "java.project.getAll"
        {
            return STARTUP_TIMEOUT;
        }
        if self.method == "workspace/executeCommand"
            && self
                .params
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|command| {
                    matches!(
                        command,
                        "vscode.java.buildWorkspace"
                            | "java.reloadBundles"
                            | "vscode.java.test.findTestTypesAndMethods"
                            | "vscode.java.test.junit.argument"
                    )
                })
        {
            BUILD_TIMEOUT
        } else {
            DEFAULT_TIMEOUT
        }
    }
}

pub async fn serve(
    listener: TcpListener,
    writer: FrameWriter,
    pending: Arc<PendingResponses>,
    prefix: String,
) {
    let mut next_id = 1u64;
    let mut handlers = JoinSet::new();
    loop {
        tokio::select! {
            connection = listener.accept(), if handlers.len() < MAX_HTTP_HANDLERS => {
                let (stream, _) = match connection {
                    Ok(connection) => connection,
                    Err(error) => {
                        crate::lsp_warn!("HTTP accept failed: {error}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let writer = writer.clone();
                let pending = pending.clone();
                let id = format!("{prefix}http-{next_id}");
                next_id += 1;
                handlers.spawn(handle_http(stream, writer, pending, id));
            }
            _ = handlers.join_next(), if !handlers.is_empty() => {}
        }
    }
}

async fn handle_http(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    writer: FrameWriter,
    pending: Arc<PendingResponses>,
    id: String,
) {
    // A partial loopback request should eventually release its handler slot.
    let Ok(Some(req)) = tokio::time::timeout(STARTUP_TIMEOUT, read_request(&mut stream)).await
    else {
        return;
    };
    if req.method == "zed/javaTestRunner/start" {
        let adapter_port = req.params["adapterPort"]
            .as_u64()
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port > 0);
        let result = match adapter_port {
            Some(port) => crate::test_runner::start(port).await,
            None => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid DAP port",
            )),
        };
        let response = match result {
            Ok((dap_port, result_port)) => serde_json::json!({
                "result": { "dapPort": dap_port, "resultPort": result_port }
            }),
            Err(error) => serde_json::json!({
                "error": { "code": -32603, "message": error.to_string() }
            }),
        };
        write_response(&mut stream, &response).await;
        return;
    }

    let timeout = req.timeout();
    let id = Value::String(id);
    let response = match pending
        .request(&writer, id.clone(), &req.method, req.params, timeout)
        .await
    {
        Ok(response) => response,
        Err(error) if error.kind() == io::ErrorKind::TimedOut => serde_json::json!({
            "jsonrpc": "2.0", "id": id, "error": { "code": -32803,
            "message": format!("Request to language server timed out after {}ms.", timeout.as_millis()) }
        }),
        Err(_) => serde_json::json!({
            "jsonrpc": "2.0", "id": id, "error": { "code": -32603,
            "message": "Failed to write request to language server." }
        }),
    };
    write_response(&mut stream, &response).await;
}

async fn read_request(stream: &mut (impl AsyncRead + AsyncWrite + Unpin)) -> Option<HttpBody> {
    let mut reader = BufReader::new(&mut *stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await.is_err() {
        return None;
    }

    if !request_line.starts_with("POST") {
        let _ = stream
            .write_all(b"HTTP/1.1 405 Method Not Allowed\r\n\r\n")
            .await;
        return None;
    }

    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.is_err() {
            return None;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(": ") {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }

    let mut body = vec![0u8; content_length];
    if reader.read_exact(&mut body).await.is_err() {
        return None;
    }

    match serde_json::from_slice(&body) {
        Ok(req) => Some(req),
        Err(_) => {
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
            None
        }
    }
}

async fn write_response(stream: &mut (impl AsyncWrite + Unpin), response: &Value) {
    let resp_body = serde_json::to_vec(response).unwrap();
    let http_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        resp_body.len()
    );
    let _ = tokio::time::timeout(RESPONSE_WRITE_TIMEOUT, async {
        stream.write_all(http_resp.as_bytes()).await?;
        stream.write_all(&resp_body).await
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxy_common::{parse_lsp_content, AsyncLspReader};
    use serde_json::json;
    use tokio::{
        io::{duplex, DuplexStream},
        task::JoinHandle,
    };

    struct HttpExchange {
        client: DuplexStream,
        lsp: AsyncLspReader<DuplexStream>,
        pending: Arc<PendingResponses>,
        handler: JoinHandle<()>,
    }

    impl HttpExchange {
        async fn start(method: &str, params: Value) -> Self {
            let (mut client, server) = duplex(4096);
            let (writer, lsp) = duplex(4096);
            let pending = Arc::new(PendingResponses::new());
            let (writer, _) = FrameWriter::start(writer);
            let handler = tokio::spawn(handle_http(
                server,
                writer,
                pending.clone(),
                "test-http-1".into(),
            ));
            let body = json!({ "method": method, "params": params }).to_string();
            let request = format!(
                "POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            client.write_all(request.as_bytes()).await.unwrap();
            Self {
                client,
                lsp: AsyncLspReader::new(lsp),
                pending,
                handler,
            }
        }

        async fn next_lsp_message(&mut self) -> Value {
            let message = self.lsp.read_message().await.unwrap().unwrap();
            parse_lsp_content(&message).unwrap()
        }

        async fn finish(mut self) -> Value {
            let mut response = String::new();
            self.client.read_to_string(&mut response).await.unwrap();
            self.handler.await.unwrap();
            let (headers, body) = response.split_once("\r\n\r\n").unwrap();
            assert!(headers.starts_with("HTTP/1.1 200 OK"));
            serde_json::from_str(body).unwrap()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn build_succeeding_after_the_default_timeout_returns_success() {
        let mut exchange = HttpExchange::start(
            "workspace/executeCommand",
            json!({
                "command": "vscode.java.buildWorkspace",
                "arguments": ["{\"mainClass\":\"example.Main\",\"isFullBuild\":false}"],
            }),
        )
        .await;
        let request = exchange.next_lsp_message().await;

        tokio::time::sleep(DEFAULT_TIMEOUT + Duration::from_secs(1)).await;
        let response = json!({ "jsonrpc": "2.0", "id": request["id"], "result": 1 });
        assert!(exchange.pending.route(&response));

        assert_eq!(exchange.finish().await, response);
    }

    #[tokio::test(start_paused = true)]
    async fn ordinary_request_timeout_cancels_the_request_and_reports_its_duration() {
        let mut exchange = HttpExchange::start(
            "workspace/executeCommand",
            json!({ "command": "vscode.java.resolveMainMethod" }),
        )
        .await;
        let request = exchange.next_lsp_message().await;

        let cancellation = exchange.next_lsp_message().await;
        let response = exchange.finish().await;

        assert_eq!(cancellation["method"], "$/cancelRequest");
        assert_eq!(cancellation["params"]["id"], request["id"]);
        assert_eq!(response["id"], request["id"]);
        assert_eq!(response["error"]["code"], -32803);
        assert_eq!(
            response["error"]["message"],
            "Request to language server timed out after 5000ms."
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_response_releases_its_handler() {
        let mut exchange = HttpExchange::start("textDocument/hover", Value::Null).await;
        let request = exchange.next_lsp_message().await;
        let response = json!({ "id": request["id"], "result": "x".repeat(8192) });
        assert!(exchange.pending.route(&response));

        // Wait until the handler has begun writing, then leave the response unread.
        assert_eq!(exchange.client.read_u8().await.unwrap(), b'H');
        tokio::time::timeout(
            RESPONSE_WRITE_TIMEOUT + Duration::from_secs(1),
            exchange.handler,
        )
        .await
        .expect("stalled response kept its handler")
        .unwrap();
    }

    #[test]
    fn build_command_in_another_method_keeps_the_default_timeout() {
        let request = HttpBody {
            method: "textDocument/hover".into(),
            params: json!({ "command": "vscode.java.buildWorkspace" }),
        };

        assert_eq!(request.timeout(), DEFAULT_TIMEOUT);
    }
}
