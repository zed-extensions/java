use std::sync::OnceLock;

use proxy_common::{
    window::{log_message, message_type},
    FrameWriter,
};

static OUTPUT: OnceLock<FrameWriter> = OnceLock::new();

/// Sends a `window/logMessage` LSP notification to stdout so that Zed
/// displays the message in its Server Logs panel.
///
/// The shared output broker serializes this with every other LSP frame.
pub fn init(output: FrameWriter) {
    let _ = OUTPUT.set(output);
}

fn send_log_message(level: u8, message: &str) {
    if let Some(output) = OUTPUT.get() {
        if !output.try_notify(&log_message(level, message)) {
            eprintln!("{message}");
        }
    }
}

#[allow(dead_code)]
pub fn error(message: &str) {
    send_log_message(message_type::ERROR, message);
}

#[allow(dead_code)]
pub fn warn(message: &str) {
    send_log_message(message_type::WARNING, message);
}

#[allow(dead_code)]
pub fn info(message: &str) {
    send_log_message(message_type::INFO, message);
}

#[allow(dead_code)]
pub fn log(message: &str) {
    send_log_message(message_type::LOG, message);
}

#[allow(dead_code)]
pub fn debug(message: &str) {
    send_log_message(message_type::DEBUG, message);
}

/// Logs a message at `Error` level (MessageType = 1) to Zed's Server Logs
/// via a `window/logMessage` LSP notification.
///
/// Supports `format!`-style arguments:
/// ```ignore
/// lsp_error!("something failed: {}", err);
/// ```
#[macro_export]
macro_rules! lsp_error {
    ($($arg:tt)*) => {
        $crate::log::error(&format!($($arg)*))
    };
}

/// Logs a message at `Warning` level (MessageType = 2) to Zed's Server Logs
/// via a `window/logMessage` LSP notification.
///
/// Supports `format!`-style arguments:
/// ```ignore
/// lsp_warn!("unexpected value: {}", val);
/// ```
#[macro_export]
macro_rules! lsp_warn {
    ($($arg:tt)*) => {
        $crate::log::warn(&format!($($arg)*))
    };
}

/// Logs a message at `Info` level (MessageType = 3) to Zed's Server Logs
/// via a `window/logMessage` LSP notification.
///
/// Supports `format!`-style arguments:
/// ```ignore
/// lsp_info!("proxy started on port {}", port);
/// ```
#[macro_export]
macro_rules! lsp_info {
    ($($arg:tt)*) => {
        $crate::log::info(&format!($($arg)*))
    };
}

/// Logs a message at `Log` level (MessageType = 4) to Zed's Server Logs
/// via a `window/logMessage` LSP notification.
///
/// Supports `format!`-style arguments:
/// ```ignore
/// lsp_log!("forwarding request id={}", id);
/// ```
#[macro_export]
macro_rules! lsp_log {
    ($($arg:tt)*) => {
        $crate::log::log(&format!($($arg)*))
    };
}

/// Logs a message at `Debug` level (MessageType = 5) to Zed's Server Logs
/// via a `window/logMessage` LSP notification.
///
/// Supports `format!`-style arguments:
/// ```ignore
/// lsp_debug!("raw message bytes: {}", raw.len());
/// ```
#[macro_export]
macro_rules! lsp_debug {
    ($($arg:tt)*) => {
        $crate::log::debug(&format!($($arg)*))
    };
}
