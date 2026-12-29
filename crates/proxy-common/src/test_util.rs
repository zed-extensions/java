//! Test helpers shared by the workspace's crates (feature `test-util`).

use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

/// Wrap a JSON body in LSP framing, the way a server transmits it.
pub fn frame(body: &str) -> Vec<u8> {
    format!("Content-Length: {}\r\n\r\n{body}", body.len()).into_bytes()
}

/// A document URI with the layout of a JDTLS decompiled class.
pub fn cached_document_uri() -> String {
    use crate::contract::{sha1_hex, DECOMPILED_DIR};
    let hash = sha1_hex("fixture");
    let entry = format!("session_{hash}_12_34_1/uri_{hash}/String.java");
    crate::path_to_file_uri(&std::env::temp_dir().join(DECOMPILED_DIR).join(entry))
}

/// A fresh, empty directory under the system temp dir, unique per call even
/// across concurrently running test binaries.
pub fn unique_temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "{label}-{}-{nanos:x}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
