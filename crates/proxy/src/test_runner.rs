use proxy_common::{contract::TestSessionPorts, encode_lsp, parse_lsp_content, AsyncLspReader};
use std::{collections::HashMap, io, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{tcp::OwnedWriteHalf, TcpListener, TcpStream},
    sync::{watch, Mutex},
    time::timeout,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const RESULT_GRACE: Duration = Duration::from_millis(500);

struct EditorOutput {
    stream: OwnedWriteHalf,
    next_seq: u64,
    reverse_requests: HashMap<u64, u64>,
}

impl EditorOutput {
    async fn send(&mut self, mut message: serde_json::Value) -> io::Result<()> {
        let sequence = self.next_seq;
        self.next_seq += 1;
        if message["type"] == "request" {
            if let Some(original) = message["seq"].as_u64() {
                self.reverse_requests.insert(sequence, original);
            }
        }
        message["seq"] = sequence.into();
        self.stream.write_all(encode_lsp(&message).as_bytes()).await
    }
}

async fn read_dap<R: AsyncRead + Unpin>(
    reader: &mut AsyncLspReader<R>,
) -> io::Result<Option<serde_json::Value>> {
    reader
        .read_message()
        .await?
        .map(|raw| {
            parse_lsp_content(&raw)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid DAP message"))
        })
        .transpose()
}

pub async fn start(adapter_port: std::num::NonZeroU16) -> io::Result<TestSessionPorts> {
    let dap = TcpListener::bind(("127.0.0.1", 0)).await?;
    let results = TcpListener::bind(("127.0.0.1", 0)).await?;
    let ports = TestSessionPorts {
        dap_port: dap
            .local_addr()?
            .port()
            .try_into()
            .map_err(io::Error::other)?,
        result_port: results
            .local_addr()?
            .port()
            .try_into()
            .map_err(io::Error::other)?,
    };
    tokio::spawn(async move {
        if let Err(error) = serve(dap, results, adapter_port.get(), CONNECT_TIMEOUT).await {
            java_proxy::lsp_warn!("Java test session ended: {error}");
        }
    });
    Ok(ports)
}

async fn serve(
    dap: TcpListener,
    results: TcpListener,
    adapter_port: u16,
    connect_timeout: Duration,
) -> io::Result<()> {
    let Ok(editor) = timeout(connect_timeout, dap.accept()).await else {
        return Ok(());
    };
    let (editor, _) = editor?;
    drop(dap);
    let adapter = timeout(
        connect_timeout,
        TcpStream::connect(("127.0.0.1", adapter_port)),
    )
    .await??;
    editor.set_nodelay(true)?;
    adapter.set_nodelay(true)?;
    let (editor_read, editor_write) = editor.into_split();
    let (adapter_read, adapter_write) = adapter.into_split();
    let output = Mutex::new(EditorOutput {
        stream: editor_write,
        next_seq: 1,
        reverse_requests: HashMap::new(),
    });
    let (finished, results_done) = watch::channel(false);
    let relay = async {
        tokio::select! {
            result = forward_requests(editor_read, adapter_write, &output) => result,
            result = forward_responses(adapter_read, &output, results_done) => result,
        }
    };
    tokio::pin!(relay);
    tokio::select! {
        result = &mut relay => result,
        result = drain_results(results, &output) => {
            if let Err(error) = result { java_proxy::lsp_warn!("Java test result connection ended: {error}"); }
            finished.send_replace(true);
            relay.await
        }
    }
}

async fn forward_requests(
    editor: impl AsyncRead + Unpin,
    mut adapter: impl AsyncWrite + Unpin,
    output: &Mutex<EditorOutput>,
) -> io::Result<()> {
    let mut reader = AsyncLspReader::new(editor);
    while let Some(mut message) = read_dap(&mut reader).await? {
        if message["type"] == "response" {
            if let Some(seq) = message["request_seq"].as_u64() {
                if let Some(original) = output.lock().await.reverse_requests.remove(&seq) {
                    message["request_seq"] = original.into();
                }
            }
        }
        adapter.write_all(encode_lsp(&message).as_bytes()).await?;
    }
    Ok(())
}

async fn forward_responses(
    adapter: impl AsyncRead + Unpin,
    output: &Mutex<EditorOutput>,
    mut results_done: watch::Receiver<bool>,
) -> io::Result<()> {
    let mut reader = AsyncLspReader::new(adapter);
    while let Some(message) = read_dap(&mut reader).await? {
        if message["type"] == "event" && message["event"] == "terminated" {
            let _ = timeout(RESULT_GRACE, results_done.wait_for(|done| *done)).await;
        }
        output.lock().await.send(message).await?;
    }
    Ok(())
}

async fn drain_results(listener: TcpListener, output: &Mutex<EditorOutput>) -> io::Result<()> {
    let (mut stream, _) = listener.accept().await?;
    drop(listener);
    let mut buffer = [0; 4096];
    let mut decoder = ResultDecoder::default();
    loop {
        let count = stream.read(&mut buffer).await?;
        if count == 0 {
            return Ok(());
        }
        for text in decoder.push(&buffer[..count]) {
            output
                .lock()
                .await
                .send(serde_json::json!({
                    "type": "event", "event": "output",
                    "body": { "category": "stderr", "output": text }
                }))
                .await?;
        }
    }
}

#[derive(Default)]
struct ResultDecoder {
    pending: Vec<u8>,
    recording: bool,
}

impl ResultDecoder {
    fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.pending.extend_from_slice(bytes);
        let mut output = Vec::new();
        loop {
            if self.pending.starts_with(b"@@<TestRunner-") {
                let marker = b"-TestRunner>";
                let Some(end) = self
                    .pending
                    .windows(marker.len())
                    .position(|window| window == marker)
                else {
                    break;
                };
                let frame: Vec<_> = self.pending.drain(..end + marker.len()).collect();
                let json = &frame[b"@@<TestRunner-".len()..end];
                if let Ok(value) = serde_json::from_slice::<serde_json::Value>(json) {
                    if matches!(value["name"].as_str(), Some("testFailed" | "error")) {
                        let attributes = &value["attributes"];
                        let name = attributes["name"]
                            .as_str()
                            .or_else(|| attributes["message"].as_str())
                            .unwrap_or("TestNG");
                        let trace = attributes["trace"].as_str().unwrap_or("");
                        output.push(format!("Test failed: {name}\n{trace}\n"));
                    }
                }
            } else if let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
                let line: Vec<_> = self.pending.drain(..=end).collect();
                let line = String::from_utf8_lossy(&line);
                let line = line.trim_end_matches(['\r', '\n']);
                if let Some(failure) = line
                    .strip_prefix("%FAILED")
                    .or_else(|| line.strip_prefix("%ERROR"))
                {
                    output.push(format!("Test failed: {}\n", failure.trim_start()));
                } else if line.starts_with("%TRACES")
                    || line.starts_with("%EXPECTS")
                    || line.starts_with("%ACTUALS")
                {
                    self.recording = true;
                    if line.starts_with("%EXPECTS") {
                        output.push("Expected:\n".into());
                    }
                    if line.starts_with("%ACTUALS") {
                        output.push("Actual:\n".into());
                    }
                } else if line.starts_with("%TRACEE")
                    || line.starts_with("%EXPECTE")
                    || line.starts_with("%ACTUALE")
                {
                    self.recording = false;
                } else if self.recording {
                    output.push(format!("{line}\n"));
                }
            } else {
                break;
            }
        }
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_message<R: AsyncRead + Unpin>(
        reader: &mut AsyncLspReader<R>,
    ) -> serde_json::Value {
        timeout(Duration::from_secs(2), read_dap(reader))
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn editor_disconnect_releases_results_with_or_without_a_connected_runner() {
        for connect_runner in [false, true] {
            let adapter = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let adapter_port = adapter.local_addr().unwrap().port();
            let dap = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let results = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = results.local_addr().unwrap();
            let mut editor = TcpStream::connect(dap.local_addr().unwrap()).await.unwrap();
            let runner = if connect_runner {
                Some(TcpStream::connect(address).await.unwrap())
            } else {
                None
            };
            let handler = tokio::spawn(serve(dap, results, adapter_port, CONNECT_TIMEOUT));
            let (mut adapter, _) = adapter.accept().await.unwrap();
            let request = serde_json::json!({"seq": 1, "type": "request", "command": "initialize"});
            editor
                .write_all(proxy_common::encode_lsp(&request).as_bytes())
                .await
                .unwrap();
            let received = test_message(&mut AsyncLspReader::new(&mut adapter)).await;
            assert_eq!(received, request);
            let response = serde_json::json!({"seq": 2, "type": "response", "request_seq": 1, "command": "initialize", "success": true});
            adapter
                .write_all(proxy_common::encode_lsp(&response).as_bytes())
                .await
                .unwrap();
            let received = test_message(&mut AsyncLspReader::new(&mut editor)).await;
            assert_eq!(received["request_seq"], 1);
            drop(editor);
            timeout(Duration::from_secs(2), handler)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(TcpStream::connect(address).await.is_err());
            if let Some(mut runner) = runner {
                let mut message = [0];
                match timeout(Duration::from_secs(1), runner.read(&mut message))
                    .await
                    .unwrap()
                {
                    Ok(0) => {}
                    Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
                    result => panic!("Expected the result connection to close, got {result:?}"),
                }
            }
        }
    }

    #[test]
    fn runner_protocol_handles_split_utf8_and_testng_frames() {
        let mut decoder = ResultDecoder::default();
        let input = "%FAILED 1,test\n%TRACES \n断言失败\n%TRACEE \n";
        let output: String = input
            .as_bytes()
            .iter()
            .flat_map(|byte| decoder.push(&[*byte]))
            .collect();
        assert!(output.contains("断言失败"));
        let input = r#"@@<TestRunner-{"name":"testFailed","attributes":{"name":"example.Test#fails","trace":"failure\nstack"}}-TestRunner>"#;
        let output: String = input
            .as_bytes()
            .iter()
            .flat_map(|byte| decoder.push(&[*byte]))
            .collect();
        assert!(output.contains("example.Test#fails"));
        assert!(output.contains("failure\nstack"));
    }

    #[tokio::test]
    async fn failures_are_sent_to_editor_before_terminated() {
        let adapter_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dap = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let results = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut editor = TcpStream::connect(dap.local_addr().unwrap()).await.unwrap();
        let mut runner = TcpStream::connect(results.local_addr().unwrap())
            .await
            .unwrap();
        let adapter_port = adapter_listener.local_addr().unwrap().port();
        let handler = tokio::spawn(serve(dap, results, adapter_port, CONNECT_TIMEOUT));
        let (mut adapter, _) = adapter_listener.accept().await.unwrap();
        runner
            .write_all("%FAILED 1,example\n%TRACES \nexpected 2 but was 1\n%TRACEE \n".as_bytes())
            .await
            .unwrap();
        drop(runner);
        adapter
            .write_all(
                proxy_common::encode_lsp(&serde_json::json!({
                    "seq": 1, "type": "event", "event": "terminated"
                }))
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut reader = AsyncLspReader::new(&mut editor);
        let mut text = String::new();
        loop {
            let message = test_message(&mut reader).await;
            if message["event"] == "terminated" {
                break;
            }
            if let Some(output) = message["body"]["output"].as_str() {
                text.push_str(output);
            }
        }
        assert!(text.contains("expected 2 but was 1"));
        editor
            .write_all(
                proxy_common::encode_lsp(&serde_json::json!({
                    "seq": 1, "type": "request", "command": "disconnect"
                }))
                .as_bytes(),
            )
            .await
            .unwrap();
        drop(editor);
        drop(adapter);
        timeout(Duration::from_secs(2), handler)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn reverse_request_responses_keep_the_adapters_original_sequence() {
        let adapter_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dap = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let results = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut editor = TcpStream::connect(dap.local_addr().unwrap()).await.unwrap();
        let adapter_port = adapter_listener.local_addr().unwrap().port();
        let handler = tokio::spawn(serve(dap, results, adapter_port, CONNECT_TIMEOUT));
        let (mut adapter, _) = adapter_listener.accept().await.unwrap();
        adapter
            .write_all(
                proxy_common::encode_lsp(&serde_json::json!({
                    "seq": 73, "type": "request", "command": "runInTerminal", "arguments": {}
                }))
                .as_bytes(),
            )
            .await
            .unwrap();
        let request = test_message(&mut AsyncLspReader::new(&mut editor)).await;
        let proxy_seq = request["seq"].as_u64().unwrap();
        assert_ne!(proxy_seq, 73);
        editor
            .write_all(
                proxy_common::encode_lsp(&serde_json::json!({
                    "seq": 1, "type": "response", "request_seq": proxy_seq,
                    "command": "runInTerminal", "success": true
                }))
                .as_bytes(),
            )
            .await
            .unwrap();
        let response = test_message(&mut AsyncLspReader::new(&mut adapter)).await;
        assert_eq!(response["request_seq"], 73);
        drop(editor);
        drop(adapter);
        timeout(Duration::from_secs(2), handler)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn both_ports_close_when_editor_never_connects() {
        let dap = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let results = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dap_address = dap.local_addr().unwrap();
        let result_address = results.local_addr().unwrap();
        serve(dap, results, 1, Duration::from_millis(25))
            .await
            .unwrap();
        assert!(TcpStream::connect(dap_address).await.is_err());
        assert!(TcpStream::connect(result_address).await.is_err());
    }
}
