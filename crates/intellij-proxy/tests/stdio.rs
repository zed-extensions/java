#![cfg(unix)]

use proxy_common::{
    contract::JavaServer, encode_lsp, file_uri_to_path, parse_lsp_content, AsyncLspReader,
};
use serde_json::{json, Value};
use std::{fs, io::Write, process::Stdio, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    process::{ChildStdout, Command},
    time::timeout,
};

async fn read_reply(reader: &mut AsyncLspReader<ChildStdout>, id: i32) -> Value {
    timeout(Duration::from_secs(5), async {
        while let Some(frame) = reader.read_message().await.unwrap() {
            let value = parse_lsp_content(&frame).unwrap();
            if value["id"] == id {
                return value;
            }
        }
        panic!("proxy exited before replying to {id}");
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn library_navigation_round_trips_through_the_intellij_executable() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("src.zip");
    let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
    zip.start_file("pkg/Lib.java", zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(b"class Lib {}").unwrap();
    zip.finish().unwrap();

    let mut proxy = Command::new(env!("CARGO_BIN_EXE_intellij-proxy"))
        .current_dir(dir.path())
        .env("TMPDIR", dir.path())
        .arg(dir.path())
        .args(["sh", "-c", "exec tee server-frames"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut editor = proxy.stdin.take().unwrap();
    let mut replies = AsyncLspReader::new(proxy.stdout.take().unwrap());
    let jar = format!("jar://{}!/pkg/Lib.java", archive.display());
    let definition = json!({"jsonrpc":"2.0","id":1,"result":{"uri":jar}});
    editor
        .write_all(encode_lsp(&definition).as_bytes())
        .await
        .unwrap();
    let cached = read_reply(&mut replies, 1).await;
    let uri = cached["result"]["uri"].as_str().unwrap();
    assert_eq!(
        fs::read_to_string(file_uri_to_path(uri).unwrap()).unwrap(),
        "class Lib {}"
    );

    let inside_library = json!({"jsonrpc":"2.0","id":2,"method":"textDocument/hover","params":{"textDocument":{"uri":uri}}});
    let foreign = json!({"jsonrpc":"2.0","id":3,"method":"textDocument/diagnostic","params":{"textDocument":{"uri":proxy_common::test_util::cached_document_uri(proxy_common::contract::DECOMPILED_DIR)}}});
    editor
        .write_all(encode_lsp(&inside_library).as_bytes())
        .await
        .unwrap();
    assert_eq!(
        read_reply(&mut replies, 2).await["params"]["textDocument"]["uri"],
        uri
    );
    editor
        .write_all(encode_lsp(&foreign).as_bytes())
        .await
        .unwrap();
    assert_eq!(
        read_reply(&mut replies, 3).await["result"],
        json!({"kind":"full","items":[]})
    );

    let workspace = dir.path().to_str().unwrap();
    let port_dir = dir.path().join("proxy");
    assert!(port_dir
        .join(JavaServer::Intellij.port_file_name(workspace))
        .is_file());
    assert!(!port_dir
        .join(JavaServer::Jdtls.port_file_name(workspace))
        .exists());
    drop(editor);
    assert!(timeout(Duration::from_secs(5), proxy.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    let wire = fs::read(dir.path().join("server-frames")).unwrap();
    let mut server_frames = proxy_common::LspReader::new(wire.as_slice());
    server_frames.read_message().unwrap().unwrap();
    let restored = server_frames.read_message().unwrap().unwrap();
    assert_eq!(
        parse_lsp_content(&restored).unwrap()["params"]["textDocument"]["uri"],
        jar
    );
    assert!(server_frames.read_message().unwrap().is_none());
    assert!(fs::read_dir(port_dir).unwrap().next().is_none());
}

fn spawn_proxy_with_server(dir: &std::path::Path, server: &str) -> tokio::process::Child {
    Command::new(env!("CARGO_BIN_EXE_intellij-proxy"))
        .current_dir(dir)
        .env("TMPDIR", dir)
        .arg(dir)
        .args(["sh", "-c", server])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap()
}

async fn program_started_by_the_server(dir: &std::path::Path) -> String {
    let file = dir.join("program-pid");
    timeout(Duration::from_secs(5), async {
        loop {
            match fs::read_to_string(&file) {
                Ok(pid) if pid.ends_with('\n') => return pid.trim().to_owned(),
                _ => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .unwrap()
}

async fn is_running(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status()
        .await
        .unwrap()
        .success()
}

async fn stops_within_five_seconds(pid: &str) -> bool {
    timeout(Duration::from_secs(5), async {
        while is_running(pid).await {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .is_ok()
}

/// The proxy publishes its port after it started the guard of the server's group.
async fn proxy_is_registered(dir: &std::path::Path) {
    let registrations = dir.join("proxy");
    timeout(Duration::from_secs(5), async {
        while !fs::read_dir(&registrations).is_ok_and(|mut entries| entries.next().is_some()) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn a_program_the_server_left_running_is_stopped_after_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let mut proxy = spawn_proxy_with_server(dir.path(), "sleep 60 & echo $! > program-pid");
    let _editor = proxy.stdin.take().unwrap();
    let program = program_started_by_the_server(dir.path()).await;
    assert!(timeout(Duration::from_secs(5), proxy.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    assert!(stops_within_five_seconds(&program).await);
}

#[tokio::test]
async fn a_program_the_server_left_running_is_stopped_after_a_killed_proxy() {
    let dir = tempfile::tempdir().unwrap();
    let server = "sleep 60 & echo $! > program-pid; exec cat";
    let mut proxy = spawn_proxy_with_server(dir.path(), server);
    let _editor = proxy.stdin.take().unwrap();
    let program = program_started_by_the_server(dir.path()).await;
    proxy_is_registered(dir.path()).await;
    assert!(is_running(&program).await);
    proxy.kill().await.unwrap();
    assert!(stops_within_five_seconds(&program).await);
}
