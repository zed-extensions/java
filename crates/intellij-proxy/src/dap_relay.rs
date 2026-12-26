//! DAP relay for the IntelliJ server's debugger.
//!
//! `start_debug_server` returns a port where intellij-server speaks the Debug
//! Adapter Protocol. Its `Source.path` values are URIs
//! (`file:///…/App.java`, `jar:///…/src.zip!/…/String.java`), which VS Code
//! tolerates but Zed does not: Zed needs an absolute file path to show the
//! current line, and without a usable frame it never asks for scopes or
//! variables. The proxy therefore answers `start_debug_server` with the port
//! of this relay, which forwards the session and rewrites source paths:
//!
//! - adapter → editor: `file://` URIs become paths; `jar:` library URIs are
//!   extracted through [`library_sources`] and become the cached file's path;
//! - editor → adapter: paths inside the library cache become their `jar:` URI
//!   again (e.g. breakpoints set in an extracted library source).
//!
//! The initialize request carries the selected JetBrains launcher ID on every connection.

use crate::library_sources;
use java_proxy::{json_walk, lsp_warn};
use proxy_common::{
    contains_subslice, contract::DebugTool, encode_lsp, file_uri_to_path, parse_lsp_content,
    AsyncLspReader,
};
use serde_json::Value;
use std::{future::Future, io, path::Path, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::sleep,
};

const ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);

pub async fn start<F: Future<Output = io::Result<u16>> + Send + 'static>(
    adapter_port: u16,
    tool: DebugTool,
    reopen: impl FnMut() -> F + Send + 'static,
) -> io::Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(serve(listener, adapter_port, tool, reopen, ACCEPT_TIMEOUT));
    Ok(port)
}

async fn serve<F: Future<Output = io::Result<u16>>>(
    listener: TcpListener,
    adapter_port: u16,
    tool: DebugTool,
    mut reopen: impl FnMut() -> F,
    idle_timeout: Duration,
) {
    let mut first_port = Some(adapter_port);
    let mut sessions = JoinSet::new();
    loop {
        tokio::select! {
            connection = listener.accept() => {
                let Ok((editor, _)) = connection else { return };
                let port = match first_port.take() {
                    Some(port) => port,
                    None => match reopen().await {
                        Ok(port) => port,
                        Err(error) => {
                            lsp_warn!("IntelliJ debug relay cannot restart the session: {error}");
                            continue;
                        }
                    },
                };
                sessions.spawn(relay_session(editor, port, tool));
            }
            Some(result) = sessions.join_next(), if !sessions.is_empty() => {
                if let Ok(Err(error)) = result {
                    lsp_warn!("IntelliJ debug session relay ended: {error}");
                }
            }
            _ = sleep(idle_timeout), if sessions.is_empty() => return,
        }
    }
}

async fn relay_session(
    mut editor: TcpStream,
    adapter_port: u16,
    tool: DebugTool,
) -> io::Result<()> {
    let mut adapter = TcpStream::connect(("localhost", adapter_port)).await?;
    editor.set_nodelay(true)?;
    adapter.set_nodelay(true)?;
    let (editor_read, editor_write) = editor.split();
    let (adapter_read, adapter_write) = adapter.split();
    tokio::select! {
        result = pump(editor_read, adapter_write, Direction::ToAdapter(tool)) => result,
        result = pump(adapter_read, editor_write, Direction::ToEditor) => result,
    }
}

#[derive(Clone, Copy)]
enum Direction {
    ToAdapter(DebugTool),
    ToEditor,
}

impl Direction {
    fn marker(self) -> &'static [u8] {
        match self {
            Self::ToEditor => b"\"source",
            Self::ToAdapter(_) => proxy_common::contract::LIBRARY_SOURCES_DIR.as_bytes(),
        }
    }
}

async fn pump(
    from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    direction: Direction,
) -> io::Result<()> {
    let mut reader = AsyncLspReader::new(from);
    let mut initializing = matches!(direction, Direction::ToAdapter(_));
    while let Some(raw) = reader.read_message().await? {
        let frame =
            if std::mem::take(&mut initializing) || contains_subslice(&raw, direction.marker()) {
                tokio::task::spawn_blocking(move || rewrite_message(raw, direction)).await?
            } else {
                raw
            };
        to.write_all(&frame).await?;
        to.flush().await?;
    }
    Ok(())
}

/// Rewrites a `Source.path`, given the library cache root.
type PathRewrite = fn(&str, Option<&Path>) -> Option<String>;

fn rewrite_message(raw: Vec<u8>, direction: Direction) -> Vec<u8> {
    let Some(mut message) = parse_lsp_content(&raw) else {
        return raw;
    };
    let rewrite: PathRewrite = match direction {
        Direction::ToAdapter(tool)
            if message["type"] == "request" && message["command"] == "initialize" =>
        {
            if let Some(args) = message["arguments"].as_object_mut() {
                args.insert("adapterID".into(), tool.adapter_id().into());
                return encode_lsp(&message).into_bytes();
            }
            return raw;
        }
        Direction::ToAdapter(_) => adapter_path,
        Direction::ToEditor => editor_path,
    };
    let root = library_sources::cache_root();
    if rewrite_sources(&mut message, &mut |path| rewrite(path, root)) {
        encode_lsp(&message).into_bytes()
    } else {
        raw
    }
}

/// Apply `rewrite` to the `path` of every DAP `Source` object: values under
/// a `source` key and elements of a `sources` array.
fn rewrite_sources(value: &mut Value, rewrite: &mut impl FnMut(&str) -> Option<String>) -> bool {
    let mut changed = false;
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                match (key.as_str(), &mut *child) {
                    ("source", Value::Object(_)) => changed |= rewrite_path(child, rewrite),
                    ("sources", Value::Array(sources)) => {
                        for source in sources.iter_mut() {
                            changed |= rewrite_path(source, rewrite);
                        }
                    }
                    _ => {}
                }
                changed |= rewrite_sources(child, rewrite);
            }
        }
        Value::Array(values) => {
            for value in values {
                changed |= rewrite_sources(value, rewrite);
            }
        }
        _ => {}
    }
    changed
}

fn rewrite_path(source: &mut Value, rewrite: &mut impl FnMut(&str) -> Option<String>) -> bool {
    match source.get_mut("path") {
        Some(Value::String(path)) => json_walk::replace_string(path, rewrite),
        _ => false,
    }
}

/// Adapter → editor: a URI becomes an absolute file path.
fn editor_path(path: &str, root: Option<&Path>) -> Option<String> {
    let file_uri = if path.starts_with("file://") {
        path.to_string()
    } else if path.starts_with("jar:") {
        library_sources::materialize_uri(path, root?)?
    } else {
        return None;
    };
    file_uri_to_path(&file_uri).map(|path| path.to_string_lossy().into_owned())
}

/// Editor → adapter: an extracted library file becomes its `jar:` URI.
fn adapter_path(path: &str, root: Option<&Path>) -> Option<String> {
    library_sources::jar_uri_for_cached(Path::new(path), root?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::time::timeout;

    fn rewrite_to_editor(mut message: Value) -> Value {
        rewrite_sources(&mut message, &mut |path| editor_path(path, None));
        message
    }

    #[test]
    fn file_uris_in_stack_frames_become_paths() {
        let message = rewrite_to_editor(json!({
            "type": "response", "command": "stackTrace",
            "body": { "stackFrames": [
                { "id": 7, "name": "main", "line": 7, "column": 1,
                  "source": { "name": "App.java", "path": "file:///Users/me/p/src/App%20One.java" } },
                { "id": 8, "name": "run", "line": 1, "column": 1,
                  "source": { "name": "Native.java", "sourceReference": 3 } }
            ]}
        }));
        assert_eq!(
            message["body"]["stackFrames"][0]["source"]["path"],
            json!("/Users/me/p/src/App One.java")
        );
        assert_eq!(
            message["body"]["stackFrames"][1]["source"].get("path"),
            None
        );
    }

    #[test]
    fn loaded_sources_and_breakpoint_events_are_rewritten() {
        let message = rewrite_to_editor(json!({
            "type": "response", "command": "loadedSources",
            "body": { "sources": [{ "name": "A.java", "path": "file:///p/A.java" }] }
        }));
        assert_eq!(message["body"]["sources"][0]["path"], json!("/p/A.java"));

        let message = rewrite_to_editor(json!({
            "type": "event", "event": "breakpoint",
            "body": { "breakpoint": { "verified": true, "source": { "path": "file:///p/B.java" } } }
        }));
        assert_eq!(
            message["body"]["breakpoint"]["source"]["path"],
            json!("/p/B.java")
        );
    }

    #[test]
    fn plain_paths_and_other_strings_are_untouched() {
        let original = json!({
            "type": "event", "event": "output",
            "body": { "output": "see file:///p/A.java", "source": { "path": "/p/A.java" } }
        });
        assert_eq!(rewrite_to_editor(original.clone()), original);
    }

    #[tokio::test]
    async fn relays_a_session_and_reopens_the_adapter_on_reconnect() {
        let first = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let second = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let second_port = second.local_addr().unwrap().port();
        let relay = start(
            first.local_addr().unwrap().port(),
            DebugTool::Gradle,
            move || async move { Ok(second_port) },
        )
        .await
        .unwrap();
        timeout(Duration::from_secs(5), async {
            for (seq, listener) in [first, second].into_iter().enumerate() {
                let mut editor = TcpStream::connect(("127.0.0.1", relay)).await.unwrap();
                let (mut adapter, _) = listener.accept().await.unwrap();
                let init = json!({"seq":0, "type":"request", "command":"initialize", "arguments":{"adapterID":"Java", "clientID":"zed"}});
                editor.write_all(encode_lsp(&init).as_bytes()).await.unwrap();
                let mut adapter_reader = AsyncLspReader::new(&mut adapter);
                let received = adapter_reader.read_message().await.unwrap().unwrap();
                let init = parse_lsp_content(&received).unwrap();
                assert_eq!(init["arguments"]["adapterID"], "intellij_gradle");
                assert_eq!(init["arguments"]["clientID"], "zed");
                let request = json!({"seq":seq, "type":"request", "command":"stackTrace"});
                editor.write_all(encode_lsp(&request).as_bytes()).await.unwrap();
                let received = adapter_reader.read_message().await.unwrap().unwrap();
                assert_eq!(parse_lsp_content(&received).unwrap(), request);
                let response = json!({"type":"response", "request_seq":seq, "body":{"stackFrames":[{"source":{"path":"file:///p/App.java"}}]}});
                adapter.write_all(encode_lsp(&response).as_bytes()).await.unwrap();
                let received = AsyncLspReader::new(&mut editor).read_message().await.unwrap().unwrap();
                assert_eq!(parse_lsp_content(&received).unwrap()["body"]["stackFrames"][0]["source"]["path"], "/p/App.java");
            }
        }).await.unwrap();
    }

    #[tokio::test]
    async fn relay_releases_its_port_only_after_the_last_session_is_idle() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let relay = listener.local_addr().unwrap();
        let adapter = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = adapter.local_addr().unwrap().port();
        let idle = Duration::from_millis(40);
        let task = tokio::spawn(serve(
            listener,
            port,
            DebugTool::Java,
            move || std::future::ready(Ok(port)),
            idle,
        ));
        let first = TcpStream::connect(relay).await.unwrap();
        let (first_adapter, _) = adapter.accept().await.unwrap();
        sleep(idle * 2).await;
        let second = TcpStream::connect(relay).await.unwrap();
        let (second_adapter, _) = adapter.accept().await.unwrap();
        drop((first, first_adapter));
        sleep(idle * 2).await;
        assert!(!task.is_finished());
        drop((second, second_adapter));
        timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert!(TcpStream::connect(relay).await.is_err());
    }

    #[test]
    fn unchanged_messages_are_forwarded_byte_for_byte() {
        let raw =
            encode_lsp(&json!({ "type": "event", "event": "stopped", "body": {} })).into_bytes();
        assert_eq!(rewrite_message(raw.clone(), Direction::ToEditor), raw);
    }
}
