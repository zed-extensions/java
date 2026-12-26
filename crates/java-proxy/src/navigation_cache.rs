//! Navigation caches shared between the language servers.
//!
//! Each server materializes sources Zed can open: JDTLS decompiles classes
//! into `jdtls_decompiled`, the IntelliJ proxy extracts library sources into
//! `intellij_library_sources` (both per-user temp dirs, see [`user_temp`]).
//! Zed attaches every Java server to every Java buffer, so a server also sees
//! the other server's cached files. Its proxy keeps them away: lifecycle
//! notifications are dropped, and requests get an empty answer, so the server
//! never loads them as stray documents or adds duplicate results.
//!
//! [`user_temp`]: crate::user_temp

use proxy_common::file_uri_to_path;
use serde_json::{json, Value};

/// What to do with an editor message about another server's cached file.
#[derive(Debug, PartialEq)]
pub enum Foreign {
    Drop,
    Respond(Value),
}

/// Route an editor message whose document lives under a cache directory
/// named `dir` that belongs to another server; `None` if it does not.
pub fn route_foreign(message: &Value, dir: &str) -> Option<Foreign> {
    if !document_is_in(message, dir) {
        return None;
    }
    if is_lifecycle_notification(message) {
        return Some(Foreign::Drop);
    }
    let id = message.get("id")?;
    let result = match message.get("method").and_then(Value::as_str)? {
        // Results the protocol does not allow to be `null`.
        "textDocument/diagnostic" => json!({ "kind": "full", "items": [] }),
        "textDocument/documentColor" | "textDocument/colorPresentation" => json!([]),
        _ => Value::Null,
    };
    Some(Foreign::Respond(
        json!({ "jsonrpc": "2.0", "id": id, "result": result }),
    ))
}

/// Whether `message` is a document lifecycle notification for a file under a
/// cache directory named `dir`.
pub fn is_lifecycle_notification_in(message: &Value, dir: &str) -> bool {
    is_lifecycle_notification(message) && document_is_in(message, dir)
}

fn is_lifecycle_notification(message: &Value) -> bool {
    matches!(
        message.get("method").and_then(Value::as_str),
        Some(
            "textDocument/didOpen"
                | "textDocument/didChange"
                | "textDocument/didSave"
                | "textDocument/didClose"
        )
    )
}

fn document_is_in(message: &Value, dir: &str) -> bool {
    message
        .pointer("/params/textDocument/uri")
        .and_then(Value::as_str)
        .and_then(file_uri_to_path)
        .is_some_and(|path| {
            proxy_common::contract::in_navigation_cache(&path.to_string_lossy(), dir)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIR: &str = "intellij_library_sources";

    fn message(method: &str, uri: &str, id: Option<u64>) -> Value {
        let mut message = json!({ "jsonrpc": "2.0", "method": method, "params": { "textDocument": { "uri": uri } } });
        if let Some(id) = id {
            message["id"] = json!(id);
        }
        message
    }

    #[test]
    fn ordinary_documents_under_a_cache_named_project_are_forwarded() {
        let uri = "file:///work/intellij_library_sources/src/String.java";
        assert_eq!(
            route_foreign(&message("textDocument/didOpen", uri, None), DIR),
            None
        );
        assert_eq!(
            route_foreign(&message("textDocument/hover", uri, Some(7)), DIR),
            None
        );
    }

    #[test]
    fn lifecycle_notifications_are_dropped() {
        let cached = proxy_common::test_util::cached_document_uri(DIR);
        assert_eq!(
            route_foreign(&message("textDocument/didOpen", &cached, None), DIR),
            Some(Foreign::Drop)
        );
        assert!(is_lifecycle_notification_in(
            &message("textDocument/didClose", &cached, None),
            DIR
        ));
        assert!(!is_lifecycle_notification_in(
            &message("textDocument/hover", &cached, Some(1)),
            DIR
        ));
        assert_eq!(
            route_foreign(
                &message("textDocument/didOpen", "file:///p/A.java", None),
                DIR
            ),
            None
        );
    }

    #[test]
    fn requests_get_empty_responses() {
        let cached = proxy_common::test_util::cached_document_uri(DIR);
        let respond = |method: &str| match route_foreign(&message(method, &cached, Some(7)), DIR) {
            Some(Foreign::Respond(response)) => response["result"].clone(),
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(respond("textDocument/hover"), Value::Null);
        assert_eq!(
            respond("textDocument/diagnostic"),
            json!({ "kind": "full", "items": [] })
        );
        assert_eq!(respond("textDocument/documentColor"), json!([]));
        assert_eq!(
            route_foreign(
                &message("textDocument/hover", "file:///p/A.java", Some(7)),
                DIR
            ),
            None
        );
    }
}
