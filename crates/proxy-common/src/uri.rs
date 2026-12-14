use percent_encoding::{
    percent_decode_str, utf8_percent_encode, AsciiSet, CONTROLS, NON_ALPHANUMERIC,
};
use std::borrow::Cow;
use std::path::{Path, PathBuf};

const PATH_ENCODE_SET: AsciiSet = NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b':')
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'@');

/// Convert a filesystem path to an RFC 3986 percent-encoded `file://` URI.
pub fn path_to_file_uri(path: &Path) -> String {
    file_uri_from_path_string(&path.to_string_lossy(), cfg!(windows))
}

/// Characters Zed percent-encodes in the `file://` URIs it sends language
/// servers (`url::Url::from_file_path`, plus `[` and `]`).
pub const ZED_PATH_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'`')
    .add(b'{')
    .add(b'}');

/// A path's `file://` URI spelled exactly the way Zed sends worktree roots.
/// Unlike [`path_to_file_uri`], this leaves `(`, `!`, `'` and similar
/// unencoded, for servers that compare URIs with Zed's verbatim.
pub fn zed_file_uri(path: &str, windows: bool) -> String {
    if !windows {
        return format!("file://{}", utf8_percent_encode(path, ZED_PATH_ENCODE_SET));
    }
    let path = normalize_windows_path(path);
    match path.strip_prefix("//") {
        Some(unc) => format!("file://{}", utf8_percent_encode(unc, ZED_PATH_ENCODE_SET)),
        None => format!(
            "file:///{}",
            utf8_percent_encode(path.trim_start_matches('/'), ZED_PATH_ENCODE_SET)
        ),
    }
}

/// Convert a `file://` URI back to a filesystem path.
///
/// This is the inverse of [`path_to_file_uri`] for the URIs this codebase
/// produces (Unix paths and Windows drive/UNC paths). Returns `None` for
/// non-`file://` URIs or invalid percent-encoding.
pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;

    #[cfg(windows)]
    {
        if let Some(path) = rest.strip_prefix('/') {
            // file:///C:/... -> C:\...
            let decoded = percent_decode_str(path).decode_utf8().ok()?;
            return Some(PathBuf::from(decoded.replace('/', "\\")));
        }
        // file://server/share/... -> \\server\share\...
        let decoded = percent_decode_str(rest).decode_utf8().ok()?;
        Some(PathBuf::from(format!("\\\\{}", decoded.replace('/', "\\"))))
    }

    #[cfg(not(windows))]
    {
        // Unix: file:///path -> /path
        let decoded = percent_decode_str(rest).decode_utf8().ok()?;
        Some(PathBuf::from(decoded.into_owned()))
    }
}

/// [`path_to_file_uri`] for a path given as a string, with the platform
/// spelled out (the WASM extension runs on a different OS than its paths).
pub fn file_uri_from_path_string(path: &str, windows: bool) -> String {
    let normalized = if windows {
        Cow::Owned(normalize_windows_path(path))
    } else {
        Cow::Borrowed(path)
    };
    if windows {
        if let Some(unc) = normalized.strip_prefix("//") {
            return format!("file://{}", utf8_percent_encode(unc, &PATH_ENCODE_SET));
        }
    }
    let prefix = if normalized.starts_with('/') {
        "file://"
    } else {
        "file:///"
    };
    format!(
        "{prefix}{}",
        utf8_percent_encode(&normalized, &PATH_ENCODE_SET)
    )
}

fn normalize_windows_path(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    if let Some(unc) = normalized.strip_prefix("//?/UNC/") {
        return format!("//{unc}");
    }
    if let Some(verbatim) = normalized.strip_prefix("//?/") {
        return verbatim.to_owned();
    }
    normalized
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_reserved_characters_in_unix_paths() {
        assert_eq!(
            file_uri_from_path_string("/tmp/Java Sources/#1%?.java", false),
            "file:///tmp/Java%20Sources/%231%25%3F.java"
        );
    }

    #[test]
    fn normalizes_and_encodes_windows_paths() {
        assert_eq!(
            file_uri_from_path_string(r"C:\Users\Jane Doe\A#1.java", true),
            "file:///C:/Users/Jane%20Doe/A%231.java"
        );
    }

    #[test]
    fn preserves_windows_unc_authority() {
        assert_eq!(
            file_uri_from_path_string(r"\\server\share\A File.java", true),
            "file://server/share/A%20File.java"
        );
    }

    #[test]
    fn converts_unix_file_uri_back_to_path() {
        assert_eq!(
            file_uri_to_path("file:///tmp/Java%20Sources/String.java").as_deref(),
            Some(Path::new("/tmp/Java Sources/String.java"))
        );
    }

    #[test]
    fn rejects_non_file_uris() {
        assert_eq!(
            file_uri_to_path("jdt://contents/java.base/String.class"),
            None
        );
    }

    #[test]
    fn normalizes_windows_verbatim_paths() {
        assert_eq!(
            file_uri_from_path_string(r"\\?\C:\Users\Jane Doe\A.java", true),
            "file:///C:/Users/Jane%20Doe/A.java"
        );
        assert_eq!(
            file_uri_from_path_string(r"\\?\UNC\server\share\A.java", true),
            "file://server/share/A.java"
        );
        assert_eq!(
            zed_file_uri(r"\\?\C:\work (copy)\A.java", true),
            "file:///C:/work%20(copy)/A.java"
        );
        assert_eq!(
            zed_file_uri(r"\\?\UNC\server\share\A.java", true),
            "file://server/share/A.java"
        );
    }

    #[test]
    fn zed_uris_keep_sub_delimiters_unencoded() {
        assert_eq!(
            zed_file_uri("/Users/me/shop (copy)", false),
            "file:///Users/me/shop%20(copy)"
        );
        assert_eq!(
            zed_file_uri("/p/a+b&c,d;e=f!g$h'i*j^k|l@m~n", false),
            "file:///p/a+b&c,d;e=f!g$h'i*j^k|l@m~n"
        );
        assert_eq!(
            zed_file_uri("/p/[x] #1 50%", false),
            "file:///p/%5Bx%5D%20%231%2050%25"
        );
        assert_eq!(
            zed_file_uri("/Users/josé", false),
            "file:///Users/jos%C3%A9"
        );
        assert_eq!(
            zed_file_uri(r"C:\Users\me\a b", true),
            "file:///C:/Users/me/a%20b"
        );
        assert_eq!(
            zed_file_uri(r"\\server\share\p", true),
            "file://server/share/p"
        );
    }
}
