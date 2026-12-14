#![cfg(unix)]

use std::{fs, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    process::{Child, Command},
    time::timeout,
};

const DEADLINE: Duration = Duration::from_secs(5);

fn proxy(workdir: &Path, script: &str) -> Child {
    Command::new(env!("CARGO_BIN_EXE_jdtls-proxy"))
        .current_dir(workdir)
        .env("TMPDIR", workdir)
        .arg(workdir)
        .args(["sh", "-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

fn assert_session_clean(workdir: &Path) {
    assert!(fs::read_dir(workdir.join("proxy"))
        .unwrap()
        .next()
        .is_none());
    for entry in fs::read_dir(workdir).unwrap().flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("jdtls_decompiled")
        {
            assert!(fs::read_dir(entry.path()).unwrap().next().is_none());
        }
    }
}

#[tokio::test]
async fn editor_eof_reaps_the_server_after_a_verbatim_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let mut proxy = proxy(dir.path(), "echo $$ > server.pid; exec cat");
    let mut input = proxy.stdin.take().unwrap();
    let mut output = proxy_common::AsyncLspReader::new(proxy.stdout.take().unwrap());
    let raw = b"content-length: 14\r\nX-Test: keep\r\n\r\n{\"id\" : \"abc\"}";
    input.write_all(raw).await.unwrap();
    timeout(DEADLINE, async {
        while let Some(frame) = output.read_message().await.unwrap() {
            if frame == raw {
                return;
            }
        }
        panic!("proxy closed before forwarding the frame");
    })
    .await
    .unwrap();
    drop(input);
    assert!(timeout(DEADLINE, proxy.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    assert_session_clean(dir.path());
    let server_pid = fs::read_to_string(dir.path().join("server.pid")).unwrap();
    let status = Command::new("kill")
        .args(["-0", server_pid.trim()])
        .stderr(Stdio::null())
        .status()
        .await
        .unwrap();
    assert!(!status.success(), "server process survived editor EOF");
}

#[tokio::test]
async fn server_exit_releases_open_stdin_and_stalled_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let mut proxy = proxy(
        dir.path(),
        r#"printf 'Content-Length: 8388608\r\n\r\n'; exec dd if=/dev/zero bs=65536 count=128 2>/dev/null"#,
    );
    // Child::wait would close stdin if the handle were still inside Child.
    let _editor_input = proxy.stdin.take().unwrap();
    let _unread_output = proxy.stdout.take().unwrap();
    assert!(timeout(DEADLINE, proxy.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    assert_session_clean(dir.path());
}
