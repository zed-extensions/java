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
}

impl JavaServer {
    /// File under `<workdir>/proxy/` holding the JDTLS proxy port for this worktree.
    pub fn port_file_name(self, workspace: &str) -> String {
        sha1_hex(workspace.trim_end_matches('/'))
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

/// Folder the JDTLS proxy writes decompiled classes into.
pub const DECOMPILED_DIR: &str = "jdtls_decompiled";

/// Recognize a generated JDTLS session without treating ordinary project files as cached sources.
pub fn in_decompiled_cache(path: &str) -> bool {
    let mut parts = path.split(['/', '\\']).peekable();
    while let Some(part) = parts.next() {
        if !is_cache_root_name(part, DECOMPILED_DIR) {
            continue;
        }
        let Some(directory) = parts.peek() else {
            continue;
        };
        let mut session = directory.split('_');
        if session.next() == Some("session")
            && session.next().is_some_and(is_digest)
            && (0..3).all(|_| session.next().is_some_and(is_decimal))
            && session.next().is_none()
        {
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
        for path in [
            format!("/tmp/{DECOMPILED_DIR}-p42-456/session_{hash}_42_456_1/uri_{hash}/A.java"),
            format!(r"C:\Temp\{DECOMPILED_DIR}\session_{hash}_42_456_1\uri_{hash}\A.java"),
        ] {
            assert!(in_decompiled_cache(&path), "{path}");
        }
        for path in [
            format!("/work/{DECOMPILED_DIR}"),
            format!("/work/{DECOMPILED_DIR}/src/A.java"),
            format!(r"C:\work\{DECOMPILED_DIR}-123\src\A.java"),
        ] {
            assert!(!in_decompiled_cache(&path), "{path}");
        }
    }

    #[test]
    fn port_files_have_a_stable_fixed_length_name() {
        let workspace = format!("/Users/test/{}", "a".repeat(200));
        let jdtls = JavaServer::Jdtls.port_file_name(&workspace);
        assert_eq!(jdtls.len(), 40);
        assert_eq!(
            jdtls,
            JavaServer::Jdtls.port_file_name(&format!("{workspace}/"))
        );
    }
}
