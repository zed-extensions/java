//! The `window/logMessage` and `window/showMessage` notifications a proxy
//! sends to the editor.

use serde::Serialize;

/// LSP `MessageType` constants as defined in the specification.
/// https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#messageType
pub mod message_type {
    pub const ERROR: u8 = 1;
    pub const WARNING: u8 = 2;
    pub const INFO: u8 = 3;
    pub const LOG: u8 = 4;
    pub const DEBUG: u8 = 5;
}

#[derive(Debug, PartialEq, Serialize)]
pub struct WindowMessage<M> {
    jsonrpc: &'static str,
    method: &'static str,
    params: WindowMessageParams<M>,
}

#[derive(Debug, PartialEq, Serialize)]
struct WindowMessageParams<M> {
    r#type: u8,
    message: M,
}

/// A line for the editor's server log.
pub fn log_message<M>(level: u8, message: M) -> WindowMessage<M> {
    window_message("window/logMessage", level, message)
}

/// A message the editor shows to the user.
pub fn show_message<M>(level: u8, message: M) -> WindowMessage<M> {
    window_message("window/showMessage", level, message)
}

fn window_message<M>(method: &'static str, level: u8, message: M) -> WindowMessage<M> {
    WindowMessage {
        jsonrpc: "2.0",
        method,
        params: WindowMessageParams {
            r#type: level,
            message,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn messages_serialize_as_lsp_notifications() {
        assert_eq!(
            serde_json::to_value(log_message(message_type::WARNING, "slow")).unwrap(),
            json!({
                "jsonrpc": "2.0",
                "method": "window/logMessage",
                "params": { "type": 2, "message": "slow" },
            })
        );
        assert_eq!(
            serde_json::to_value(show_message(message_type::ERROR, "failed".to_string())).unwrap(),
            json!({
                "jsonrpc": "2.0",
                "method": "window/showMessage",
                "params": { "type": 1, "message": "failed" },
            })
        );
    }
}
