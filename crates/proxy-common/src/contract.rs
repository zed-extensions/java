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

/// Returns the registration name for this server and worktree.
pub const PROXY_ID: &str = "zed/java/proxyId";
pub const START_INTELLIJ_DEBUG: &str = "zed/intellij/startDebugSession";
pub const START_TEST_RELAY: &str = "zed/javaTestRunner/start";

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartTestRelay {
    pub adapter_port: std::num::NonZeroU16,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TestSessionPorts {
    pub dap_port: std::num::NonZeroU16,
    pub result_port: std::num::NonZeroU16,
}

/// The extension passes this as the first launcher argument after explicit user acceptance.
pub const INTELLIJ_ACCEPT_EULA: &str = "--accept-eula";

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DebugTool {
    #[default]
    Java,
    Gradle,
    Bazel,
}

impl DebugTool {
    pub fn adapter_id(self) -> &'static str {
        match self {
            Self::Java => "intellij_jvm",
            Self::Gradle => "intellij_gradle",
            Self::Bazel => "intellij_bazel",
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct IntellijDebugSession {
    pub workspace_uri: String,
    pub tool: DebugTool,
}

/// Folder the IntelliJ proxy extracts library sources into.
pub const LIBRARY_SOURCES_DIR: &str = "intellij_library_sources";
/// Folder the JDTLS proxy writes decompiled classes into.
pub const DECOMPILED_DIR: &str = "jdtls_decompiled";

pub const ENTRY_CACHE: &str = "entries-v2";

/// Recognize layouts written by either proxy, including earlier archive caches.
pub fn in_navigation_cache(path: &str, cache: &str) -> bool {
    let mut parts = path.split(['/', '\\']);
    while let Some(part) = parts.next() {
        if !is_cache_root_name(part, cache) {
            continue;
        }
        let mut tail = parts.clone();
        let Some(first) = tail.next() else { continue };
        let generated = match cache {
            LIBRARY_SOURCES_DIR if first == ENTRY_CACHE => {
                tail.next().is_some_and(is_digest) && tail.next().is_some_and(is_digest)
            }
            LIBRARY_SOURCES_DIR => is_digest(first),
            DECOMPILED_DIR => {
                let mut session = first.split('_');
                session.next() == Some("session")
                    && session.next().is_some_and(is_digest)
                    && (0..3).all(|_| session.next().is_some_and(is_decimal))
                    && session.next().is_none()
            }
            _ => false,
        };
        if generated {
            return true;
        }
    }
    false
}

fn is_digest(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_decimal(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_cache_root_name(part: &str, cache: &str) -> bool {
    let Some(suffix) = part.strip_prefix(cache) else {
        return false;
    };
    if let Some((pid, stamp)) = suffix.strip_prefix("-p").and_then(|s| s.split_once('-')) {
        return is_decimal(pid) && is_decimal(stamp);
    }
    suffix.is_empty() || suffix.strip_prefix('-').is_some_and(is_decimal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_relay_wire_format_uses_distinct_nonzero_ports() {
        use serde_json::{from_value, json, to_value};
        assert_eq!(START_TEST_RELAY, "zed/javaTestRunner/start");
        let request: StartTestRelay = from_value(json!({"adapterPort": 4040})).unwrap();
        assert_eq!(request.adapter_port.get(), 4040);
        assert!(from_value::<StartTestRelay>(json!({"adapterPort": 0})).is_err());
        let response: TestSessionPorts =
            from_value(json!({"dapPort": 5050, "resultPort":6060})).unwrap();
        assert_eq!(response.dap_port.get(), 5050);
        assert_eq!(response.result_port.get(), 6060);
        assert_eq!(
            to_value(response).unwrap(),
            json!({"dapPort":5050, "resultPort":6060})
        );
        assert!(from_value::<TestSessionPorts>(json!({"dapPort":1,"resultPort":65536})).is_err());
    }

    #[test]
    fn recognizes_generated_layouts_without_reserving_project_names() {
        let hash = sha1_hex("example");
        assert!(in_navigation_cache(
            &format!(r"C:\Temp\intellij_library_sources-123\{ENTRY_CACHE}\{hash}\{hash}\A.java"),
            LIBRARY_SOURCES_DIR
        ));
        assert!(in_navigation_cache(
            &format!("/tmp/intellij_library_sources/{hash}/pkg/A.java"),
            LIBRARY_SOURCES_DIR
        ));
        assert!(in_navigation_cache(
            &format!("/tmp/jdtls_decompiled-p42-456/session_{hash}_42_456_1/uri_{hash}/A.java"),
            DECOMPILED_DIR
        ));
        for cache in [LIBRARY_SOURCES_DIR, DECOMPILED_DIR] {
            for path in [
                format!("/work/{cache}"),
                format!("/work/{cache}/src/A.java"),
                format!(r"C:\work\{cache}-123\src\A.java"),
            ] {
                assert!(!in_navigation_cache(&path, cache), "{path}");
            }
        }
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
