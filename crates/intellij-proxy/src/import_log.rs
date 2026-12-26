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

use proxy_common::contains_subslice;
use serde_json::{json, Value};

const IMPORT_LOG: &str = "intellij/importLog";
/// The most of a failure's text shown in the message.
const MAX_FAILURE_CHARS: usize = 300;
/// LSP `MessageType`.
const ERROR: u64 = 1;
const INFO: u64 = 3;

/// Whether a raw server message may be a line of the import log.
pub fn may_concern(raw: &[u8]) -> bool {
    contains_subslice(raw, IMPORT_LOG.as_bytes())
}

/// What the editor gets in place of `message`, or `None` when it is not a
/// line of the import log.
pub fn translate(message: &Value) -> Option<Value> {
    if message["method"] != IMPORT_LOG {
        return None;
    }
    let params = &message["params"];
    let text = params["message"].as_str().unwrap_or_default();
    if params["failed"] == true {
        return Some(failure_message(text));
    }
    let kind = params["type"].as_u64().unwrap_or(INFO);
    Some(notification(
        "window/logMessage",
        json!({ "type": kind, "message": format!("[import] {text}") }),
    ))
}

/// The message for a failed import. Zed renders it as Markdown, so the
/// server's text goes into a code block, without the backticks that could end
/// the block.
fn failure_message(text: &str) -> Value {
    // The first line says what failed; the command line that failed follows.
    let first_line = text.trim().lines().next().unwrap_or_default();
    let cause = cut(first_line.trim_end_matches(':'), MAX_FAILURE_CHARS).replace('`', "'");
    let cause = match cause.as_str() {
        "" => String::new(),
        cause => format!(":\n```\n{cause}\n```"),
    };
    notification(
        "window/showMessage",
        json!({
            "type": ERROR,
            "message": format!(
                "The project import failed{cause}\nThe build output is in the server's log \
                 (dev: open language server logs)."
            ),
        }),
    )
}

fn notification(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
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

    const HINT: &str = "The build output is in the server's log (dev: open language server logs).";

    fn import_log(params: Value) -> Value {
        notification(IMPORT_LOG, params)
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
            notification(
                "window/logMessage",
                json!({
                    "type": 2,
                    "message": "[import] Maven runs on the server's own JVM (Java 25).",
                }),
            )
        );

        let untyped = import_log(json!({ "message": "Workspace imported successfully" }));
        assert_eq!(translate(&untyped).unwrap()["params"]["type"], INFO);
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
            notification(
                "window/showMessage",
                json!({
                    "type": ERROR,
                    "message": format!(
                        "The project import failed:\n```\nFailed to import Maven project in \
                         /project\n```\n{HINT}"
                    ),
                }),
            )
        );
    }

    #[test]
    fn the_servers_text_cannot_format_the_message() {
        let failure = failure_message("``` [click](https://example.com) `x`");
        assert_eq!(
            failure["params"]["message"],
            format!("The project import failed:\n```\n''' [click](https://example.com) 'x'\n```\n{HINT}")
        );

        let long = failure_message(&"é".repeat(MAX_FAILURE_CHARS + 1));
        let cut_off = format!("{}…\n", "é".repeat(MAX_FAILURE_CHARS));
        assert!(long["params"]["message"]
            .as_str()
            .unwrap()
            .contains(&cut_off));

        assert_eq!(
            failure_message(" \n")["params"]["message"],
            format!("The project import failed\n{HINT}")
        );
    }

    #[test]
    fn other_messages_are_not_translated() {
        let hover = json!({ "jsonrpc": "2.0", "id": 1, "result": { "contents": IMPORT_LOG } });
        let state = notification(
            "intellij/workspaceImportState",
            json!({ "phase": "FINISHED" }),
        );
        assert!(may_concern(hover.to_string().as_bytes()));
        assert_eq!(translate(&hover), None);
        assert!(!may_concern(state.to_string().as_bytes()));
        assert_eq!(translate(&state), None);
    }
}
