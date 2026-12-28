//! Primitives shared by the Zed Java extension's native binaries
//! (the JDTLS and IntelliJ proxies and the Gradle bridge):
//!
//! With the Tokio feature enabled, both binaries can use the buffered frame reader,
//! ordered writer, request/reply routing, and platform process supervision.

pub mod contract;
#[cfg(feature = "tokio")]
mod frame_writer;
pub mod fs;
pub mod lsp;
#[cfg(feature = "tokio")]
pub mod platform;
#[cfg(any(test, feature = "test-util"))]
pub mod test_util;
#[cfg(feature = "tokio")]
pub use frame_writer::FrameWriter;
#[cfg(feature = "tokio")]
mod pending;
#[cfg(feature = "tokio")]
pub use pending::PendingResponses;
pub mod uri;
pub mod window;

#[cfg(feature = "tokio")]
pub use lsp::AsyncLspReader;
pub use lsp::{
    contains_subslice, encode_lsp, lsp_body, parse_content_length, parse_lsp_content, raw_has_id,
    write_raw, write_to_stdout, LspReader, CONTENT_LENGTH, HEADER_SEP,
};

pub use uri::{file_uri_to_path, path_to_file_uri, zed_file_uri, ZED_PATH_ENCODE_SET};
