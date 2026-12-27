//! The build tool's output of a project import, in the server's log.
//!
//! While it imports a Maven or Gradle project the server sends every line the
//! build tool writes as `intellij/importLog`, a notification of its own that
//! an editor does not know. Its `type` is an LSP `MessageType`, and `failed`
//! is set on the line that ends the import of a folder without a result.
//!
//! The editor gets each line as `window/logMessage` in its place, and a
//! failed import as `window/showMessage`. The server shows the progress of
//! the import itself, with standard work done progress, and writes the
//! failure to the log itself.

use proxy_common::{
    contains_subslice,
    window::{log_message, message_type, show_message, WindowMessage},
};
use serde_json::Value;

const IMPORT_LOG: &str = "intellij/importLog";
/// The most of a failure's text shown in the message.
const MAX_FAILURE_CHARS: usize = 300;

/// Whether a raw server message may be a line of the import log.
pub fn may_concern(raw: &[u8]) -> bool {
    contains_subslice(raw, IMPORT_LOG.as_bytes())
}

/// What the editor gets in place of `message`, or `None` when it is not a
/// line of the import log.
pub fn translate(message: &Value) -> Option<WindowMessage<String>> {
    if message["method"] != IMPORT_LOG {
        return None;
    }
    let params = &message["params"];
    let text = params["message"].as_str().unwrap_or_default();
    if params["failed"] == true {
        return Some(show_message(message_type::ERROR, failure_text(text)));
    }
    Some(log_message(
        level(&params["type"]),
        format!("[import] {text}"),
    ))
}

/// The server's `type` when it is an LSP `MessageType`.
fn level(kind: &Value) -> u8 {
    kind.as_u64()
        .and_then(|kind| u8::try_from(kind).ok())
        .filter(|kind| (message_type::ERROR..=message_type::DEBUG).contains(kind))
        .unwrap_or(message_type::INFO)
}

/// The text for a failed import. Zed renders it as Markdown, so the server's
/// text goes into a code block, without the backticks that could end the
/// block.
fn failure_text(text: &str) -> String {
    // The first line says what failed; the command line that failed follows.
    let first_line = text.trim().lines().next().unwrap_or_default();
    let cause = cut(first_line.trim_end_matches(':'), MAX_FAILURE_CHARS).replace('`', "'");
    let cause = match cause.as_str() {
        "" => String::new(),
        cause => format!(":\n```\n{cause}\n```"),
    };
    format!(
        "The project import failed{cause}\nThe build output is in the server's log \
         (dev: open language server logs)."
    )
}

/// `text`, with `…` in place of what comes after `max` characters.
fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HINT: &str = "The build output is in the server's log (dev: open language server logs).";

    fn import_log(params: Value) -> Value {
        json!({ "jsonrpc": "2.0", "method": IMPORT_LOG, "params": params })
    }

    #[test]
    fn a_line_of_build_output_becomes_a_log_message_of_the_same_type() {
        let warning = import_log(json!({
            "message": "Maven runs on the server's own JVM (Java 25).",
            "type": 2,
            "tool": "Maven",
            "folderUri": "file:///project/",
            "started": false,
            "succeeded": false,
            "failed": false,
        }));
        assert_eq!(
            translate(&warning).unwrap(),
            log_message(
                message_type::WARNING,
                "[import] Maven runs on the server's own JVM (Java 25).".to_string(),
            )
        );

        let untyped = import_log(json!({ "message": "Workspace imported successfully" }));
        assert_eq!(
            translate(&untyped).unwrap(),
            log_message(
                message_type::INFO,
                "[import] Workspace imported successfully".to_string(),
            )
        );
    }

    #[test]
    fn a_type_that_is_no_message_type_becomes_info() {
        assert_eq!(level(&json!(4)), message_type::LOG);
        assert_eq!(level(&json!(0)), message_type::INFO);
        assert_eq!(level(&json!(6)), message_type::INFO);
        assert_eq!(level(&json!(256)), message_type::INFO);
        assert_eq!(level(&json!("error")), message_type::INFO);
    }

    #[test]
    fn a_failed_import_is_shown_without_its_command_line() {
        let failed = import_log(json!({
            "message": "Failed to import Maven project in /project:\n[mvn, -f, /project/pom.xml] returned 1",
            "type": 1,
            "failed": true,
        }));

        assert_eq!(
            translate(&failed).unwrap(),
            show_message(
                message_type::ERROR,
                format!(
                    "The project import failed:\n```\nFailed to import Maven project in \
                     /project\n```\n{HINT}"
                ),
            )
        );
    }

    #[test]
    fn the_servers_text_cannot_format_the_message() {
        assert_eq!(
            failure_text("``` [click](https://example.com) `x`"),
            format!("The project import failed:\n```\n''' [click](https://example.com) 'x'\n```\n{HINT}")
        );

        let long = failure_text(&"é".repeat(MAX_FAILURE_CHARS + 1));
        let cut_off = format!("{}…\n", "é".repeat(MAX_FAILURE_CHARS));
        assert!(long.contains(&cut_off));

        assert_eq!(
            failure_text(" \n"),
            format!("The project import failed\n{HINT}")
        );
    }

    #[test]
    fn other_messages_are_not_translated() {
        let hover = json!({ "jsonrpc": "2.0", "id": 1, "result": { "contents": IMPORT_LOG } });
        let state = json!({
            "jsonrpc": "2.0",
            "method": "intellij/workspaceImportState",
            "params": { "phase": "FINISHED" },
        });
        assert!(may_concern(hover.to_string().as_bytes()));
        assert_eq!(translate(&hover), None);
        assert!(!may_concern(state.to_string().as_bytes()));
        assert_eq!(translate(&state), None);
    }
}
