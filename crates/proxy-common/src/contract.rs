//! What the Zed extension and its native proxies must agree on: where its HTTP port is published,
//! and the navigation-cache folders. Both sides use these definitions, so a
//! change cannot leave one side behind.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha1::{Digest, Sha1};

/// Lowercase hex SHA-1 of `input`: names files and folders keyed by paths
/// or URIs without length or character limits.
pub fn sha1_hex(input: &str) -> String {
    hex::encode(Sha1::digest(input.as_bytes()))
}

/// The language server a proxy fronts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JavaServer {
    /// JDTLS (the default): `jdt://` decompilation, completion re-ranking.
    Jdtls,
    /// The IntelliJ server: `jar:` library sources, debug relay.
    Intellij,
}

impl JavaServer {
    /// File under `<workdir>/proxy/` holding the HTTP port of this server's
    /// proxy for `workspace`. Per mode, so a JDTLS and an IntelliJ proxy on
    /// the same worktree do not collide.
    pub fn port_file_name(self, workspace: &str) -> String {
        let id = sha1_hex(workspace.trim_end_matches('/'));
        match self {
            Self::Jdtls => id,
            Self::Intellij => format!("{id}-intellij"),
        }
    }
}

/// Body of an HTTP POST to the proxy's side channel: an LSP request the proxy
/// forwards to its server (or handles itself), answered with the server's
/// JSON-RPC response.
#[derive(Debug, Serialize, Deserialize)]
pub struct ProxyRequest {
    pub method: String,
    pub params: Value,
}

/// Folder the IntelliJ proxy extracts library sources into.
pub const LIBRARY_SOURCES_DIR: &str = "intellij_library_sources";
/// Folder the JDTLS proxy writes decompiled classes into.
pub const DECOMPILED_DIR: &str = "jdtls_decompiled";

/// Cache paths come from the host even when the caller runs in WASI.
pub fn in_navigation_cache(path: &str, cache: &str) -> bool {
    path.split(['/', '\\']).any(|part| {
        let Some(suffix) = part.strip_prefix(cache) else {
            return false;
        };
        if suffix.is_empty() {
            return true;
        }
        fn digits(s: &str) -> bool {
            !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
        }
        match suffix.strip_prefix("-p").and_then(|s| s.split_once('-')) {
            Some((pid, time)) => digits(pid) && digits(time),
            None => suffix.strip_prefix('-').is_some_and(digits),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_host_cache_components() {
        assert!(in_navigation_cache(
            r"C:\Temp\intellij_library_sources-123\A.java",
            LIBRARY_SOURCES_DIR
        ));
        assert!(in_navigation_cache(
            "/tmp/jdtls_decompiled-p123-456/file",
            DECOMPILED_DIR
        ));
        assert!(!in_navigation_cache(
            "/work/my-intellij_library_sources/A.java",
            LIBRARY_SOURCES_DIR
        ));
        assert!(!in_navigation_cache(
            "/work/jdtls_decompiled-tools/A.java",
            DECOMPILED_DIR
        ));
    }

    #[test]
    fn port_files_are_per_mode_and_fixed_length() {
        let workspace = format!("/Users/test/{}", "a".repeat(200));
        let jdtls = JavaServer::Jdtls.port_file_name(&workspace);
        assert_eq!(jdtls.len(), 40);
        assert_eq!(
            jdtls,
            JavaServer::Jdtls.port_file_name(&format!("{workspace}/"))
        );
        assert_eq!(
            JavaServer::Intellij.port_file_name(&workspace),
            format!("{jdtls}-intellij")
        );
    }
}
