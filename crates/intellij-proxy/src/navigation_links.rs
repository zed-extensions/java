//! Hover/documentation link rewriting for the IntelliJ server.
//!
//! intellij-server renders symbol links in Markdown as VS Code command URIs:
//!
//! ```text
//! [`java.lang.System`](command:jetbrains.navigateToLocation?%5B%22jar%3A...System.java%22%2C101%2C19%5D)
//! ```
//!
//! The query is a percent-encoded JSON array `[uri, line, column]` (0-based).
//! Zed cannot run VS Code commands and hands the URL to the OS, which fails.
//! Zed *does* open `file://<path>#L<line>` links in the editor and jumps to
//! the (1-based) line, so each command link is rewritten to that form. `jar:`
//! targets go through [`library_sources`] extraction first. Links whose target
//! cannot be resolved are unwrapped to their plain label rather than left as
//! a link that fails to open.
//!
//! Javadoc `{@docRoot}` links arrive as raw `jar:` links instead (with the
//! placeholder left in place); those are normalized and extracted the same way.

use percent_encoding::percent_decode_str;
use serde_json::Value;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

use crate::library_sources;
use java_proxy::json_walk;

const NAVIGATE_COMMAND: &str = "command:jetbrains.navigateToLocation?";
/// Raw Javadoc links into an archive, e.g. `{@docRoot}` references resolved
/// against the source zip: `[text](jar:file%3A////…/src.zip!/…/ValueBased.html)`.
const JAR_LINK: &str = "](jar:";

/// Whether a raw LSP message may contain a link this module rewrites.
pub fn may_contain_links(raw: &[u8]) -> bool {
    proxy_common::contains_subslice(raw, NAVIGATE_COMMAND.as_bytes())
        || proxy_common::contains_subslice(raw, JAR_LINK.as_bytes())
}

/// JSON keys holding Markdown documentation (`MarkupContent.value`, hover
/// `contents`, completion/signature `documentation`). Nothing else — e.g. edit
/// text that happens to contain a link — is touched.
const DOC_KEYS: &[&str] = &["value", "contents", "documentation"];

/// Rewrite unopenable links in the documentation fields of `message`.
/// Returns whether anything changed.
pub fn rewrite_in(message: &mut Value, root: &Path) -> bool {
    json_walk::rewrite_fields(message, DOC_KEYS, &mut |text| {
        if !(text.contains(NAVIGATE_COMMAND) || text.contains(JAR_LINK)) {
            return None;
        }
        let rewritten = rewrite_markdown(text, root);
        (rewritten != text).then_some(rewritten)
    })
}

/// A Markdown inline link `[label](destination)` starting at byte `start`.
struct Link<'a> {
    label: &'a str,
    destination: &'a str,
    /// Byte index just past the closing `)`.
    end: usize,
}

fn rewrite_markdown(markdown: &str, root: &Path) -> String {
    let bytes = markdown.as_bytes();
    let mut out = String::with_capacity(markdown.len());
    let mut copied = 0;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            // A `[` that is escaped or inside a code span (e.g. `[0, n)`) does
            // not start a link, and must not swallow the links after it.
            b'\\' => index += 2,
            b'`' => index = skip_code_span(bytes, index) + 1,
            b'[' => {
                let start = index;
                let Some(link) = parse_link(markdown, start) else {
                    index += 1;
                    continue;
                };
                if let Some(replacement) = replace_link(&link, root) {
                    out.push_str(&markdown[copied..start]);
                    out.push_str(&replacement);
                    copied = link.end;
                }
                index = link.end;
            }
            _ => index += 1,
        }
    }
    out.push_str(&markdown[copied..]);
    out
}

/// What a link becomes: a rewritten link, its bare label when the target
/// cannot be opened, or `None` to leave links we do not handle untouched.
fn replace_link(link: &Link<'_>, root: &Path) -> Option<String> {
    let target = if let Some(query) = link.destination.strip_prefix(NAVIGATE_COMMAND) {
        resolve_navigation(query, root)
    } else if link.destination.starts_with("jar:") {
        resolve_jar_link(link.destination, root)
    } else {
        return None;
    };
    Some(match target {
        Some(target) => format!("[{}]({target})", link.label),
        None => link.label.to_string(),
    })
}

/// Parse `[label](destination)` at `start` (which must be `[`), following
/// CommonMark where it matters here: labels may contain balanced brackets
/// (`int[]`) and code spans; destinations may be `<…>` or contain balanced
/// parentheses (`…/jdk(21)/lib/src.zip`).
fn parse_link(text: &str, start: usize) -> Option<Link<'_>> {
    let bytes = text.as_bytes();
    let label_end = matching_bracket(bytes, start)?;
    if bytes.get(label_end + 1) != Some(&b'(') {
        return None;
    }
    let dest_start = label_end + 2;
    let (destination, end) = if bytes.get(dest_start) == Some(&b'<') {
        let close = dest_start + 1 + text[dest_start + 1..].find('>')?;
        if bytes.get(close + 1) != Some(&b')') {
            return None;
        }
        (&text[dest_start + 1..close], close + 2)
    } else {
        let close = closing_paren(bytes, dest_start)?;
        (&text[dest_start..close], close + 1)
    };
    Some(Link {
        label: &text[start + 1..label_end],
        destination,
        end,
    })
}

/// Index of the `]` closing the `[` at `open`, skipping escapes and code spans.
fn matching_bracket(bytes: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = open;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 1,
            b'`' => index = skip_code_span(bytes, index),
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            b'\n' if bytes.get(index + 1) == Some(&b'\n') => return None,
            _ => {}
        }
        index += 1;
    }
    None
}

/// Given a backtick run at `start`, return the index of the last backtick of
/// the matching closing run (or of the opening run if unmatched). Inline code
/// spans end at a blank line; longer runs may be fenced code blocks.
fn skip_code_span(bytes: &[u8], start: usize) -> usize {
    let run = bytes[start..].iter().take_while(|&&b| b == b'`').count();
    let mut index = start + run;
    while index < bytes.len() {
        if run < 3 && bytes[index] == b'\n' && bytes.get(index + 1) == Some(&b'\n') {
            break;
        }
        if bytes[index] == b'`' {
            let close_run = bytes[index..].iter().take_while(|&&b| b == b'`').count();
            if close_run == run {
                return index + run - 1;
            }
            index += close_run;
        } else {
            index += 1;
        }
    }
    start + run - 1
}

/// Index of the `)` ending a destination that starts at `start`, allowing
/// balanced parentheses inside it.
fn closing_paren(bytes: &[u8], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = start;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 1,
            b'(' => depth += 1,
            b')' if depth == 0 => return Some(index),
            b')' => depth -= 1,
            b'\n' => return None,
            _ => {}
        }
        index += 1;
    }
    None
}

/// Turn the encoded `[uri, line, column]` query into an openable
/// `file://…#L<line>` URL.
fn resolve_navigation(query: &str, root: &Path) -> Option<String> {
    let decoded = percent_decode_str(query).decode_utf8().ok()?;
    let args: Value = serde_json::from_str(&decoded).ok()?;
    let uri = args.get(0)?.as_str()?;
    let line = args.get(1).and_then(Value::as_u64).unwrap_or(0);

    let file_uri = if uri.starts_with("file://") {
        uri.to_string()
    } else {
        library_sources::materialize_uri(uri, root)?
    };
    Some(format!("{file_uri}#L{}", line + 1))
}

/// Resolve a raw `jar:` Javadoc link to the extracted file, or — for JDK
/// `src.zip` entries that are not shipped (e.g. `doc-files/*.html`) — to the
/// matching page of the online JDK API documentation.
fn resolve_jar_link(url: &str, root: &Path) -> Option<String> {
    let uri = normalize_jar_link(url)?;
    library_sources::materialize_synthesized_uri(&uri, root).or_else(|| jdk_online_doc(&uri))
}

/// `jar:///<jdk>/lib/src.zip!/<module>/<path>` →
/// `https://docs.oracle.com/en/java/javase/<major>/docs/api/<module>/<path>`,
/// with `<major>` read from `<jdk>/release`.
fn jdk_online_doc(uri: &str) -> Option<String> {
    let jar = library_sources::parse_jar_uri(uri)?;
    if jar.archive.file_name()? != "src.zip" {
        return None;
    }
    let major = jdk_major_version_of(jar.archive.parent()?.parent()?)?;
    // The entry as spelled in the URI (still percent-encoded).
    let entry = &uri[jar.prefix.len()..];
    Some(format!(
        "https://docs.oracle.com/en/java/javase/{major}/docs/api/{entry}"
    ))
}

/// Major version from a JDK `release` file (`JAVA_VERSION="25.0.2"` → 25).
/// The major version of the JDK at `home`, read from its `release` file once.
fn jdk_major_version_of(home: &Path) -> Option<u32> {
    static VERSIONS: OnceLock<Mutex<HashMap<PathBuf, Option<u32>>>> = OnceLock::new();
    let versions = VERSIONS.get_or_init(Default::default);
    if let Some(version) = versions.lock().unwrap().get(home) {
        return *version;
    }
    let version = std::fs::read_to_string(home.join("release"))
        .ok()
        .and_then(|release| jdk_major_version(&release));
    versions.lock().unwrap().insert(home.to_path_buf(), version);
    version
}

fn jdk_major_version(release: &str) -> Option<u32> {
    let version = release
        .lines()
        .find_map(|line| line.strip_prefix("JAVA_VERSION="))?
        .trim()
        .trim_matches('"');
    let major = version.split(['.', '+', '-']).next()?.parse().ok()?;
    // Pre-9 versions are "1.8.0_x"; Oracle's online layout differs there.
    (major >= 9).then_some(major)
}

/// Normalize Javadoc-style archive links into the `jar:///<archive>!/<entry>`
/// form the server uses for locations:
///
/// - percent-decodes (`jar:file%3A////…` → `jar:file:////…`),
/// - collapses the `file:` scheme and redundant slashes,
/// - resolves an unexpanded `{@docRoot}` to the archive root,
/// - drops any `#anchor`.
fn normalize_jar_link(url: &str) -> Option<String> {
    let decoded = percent_decode_str(url).decode_utf8().ok()?;
    let rest = decoded.strip_prefix("jar:")?;
    let (archive, entry) = rest.split_once("!/")?;
    let archive = archive.strip_prefix("file:").unwrap_or(archive);
    let archive = archive.trim_start_matches('/');
    let entry = entry
        .rsplit_once("{@docRoot}/")
        .map_or(entry, |(_, after)| after);
    let entry = entry.split('#').next().unwrap_or(entry);
    if archive.is_empty() || entry.is_empty() {
        return None;
    }
    // Keep spaces and other path characters encoded for the URI form.
    let archive = percent_encoding::utf8_percent_encode(archive, ARCHIVE_ENCODE_SET);
    Some(format!("jar:///{archive}!/{entry}"))
}

/// Characters re-encoded in the archive path of a normalized `jar:` URI.
const ARCHIVE_ENCODE_SET: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS
    .add(b' ')
    .add(b'%')
    .add(b'#')
    .add(b'?');

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn command_link(label: &str, uri: &str, line: u64) -> String {
        let args = json!([uri, line, 0]).to_string();
        let encoded: String =
            percent_encoding::utf8_percent_encode(&args, percent_encoding::NON_ALPHANUMERIC)
                .to_string();
        format!("[{label}]({NAVIGATE_COMMAND}{encoded})")
    }

    #[test]
    fn rewrites_project_links_to_file_line_links() {
        let root = Path::new("/nonexistent-cache");
        let markdown = format!(
            "From class: {}\n```java\nint x\n```",
            command_link("`example.App`", "file:///p/src/App.java", 2)
        );
        let mut value = json!({ "contents": { "value": markdown } });
        assert!(rewrite_in(&mut value, root));
        assert_eq!(
            value["contents"]["value"],
            json!("From class: [`example.App`](file:///p/src/App.java#L3)\n```java\nint x\n```")
        );
    }

    #[test]
    fn unwraps_links_that_cannot_be_resolved() {
        let root = Path::new("/nonexistent-cache");
        let markdown = format!(
            "See {} and {}.",
            command_link("`A.b()`", "jar:///missing.jar!/A.class", 5),
            command_link("`C`", "file:///p/C.java", 0),
        );
        assert_eq!(
            rewrite_markdown(&markdown, root),
            "See `A.b()` and [`C`](file:///p/C.java#L1)."
        );
    }

    #[test]
    fn normalizes_doc_root_links() {
        assert_eq!(
            normalize_jar_link(
                "jar:file%3A////Users/me/jdk/lib/src.zip!/java.base/java/lang/\
                 %7B@docRoot%7D/java.base/java/lang/doc-files/ValueBased.html"
            )
            .as_deref(),
            Some("jar:///Users/me/jdk/lib/src.zip!/java.base/java/lang/doc-files/ValueBased.html")
        );
        assert_eq!(
            normalize_jar_link("jar:file:///C:/jdk/lib/src.zip!/a/B.html#anchor").as_deref(),
            Some("jar:///C:/jdk/lib/src.zip!/a/B.html")
        );
        assert_eq!(
            normalize_jar_link("jar:file:///Library/Application Support/x.jar!/a.html").as_deref(),
            Some("jar:///Library/Application%20Support/x.jar!/a.html")
        );
    }

    #[test]
    fn jdk_doc_files_fall_back_to_online_docs() {
        let jdk = proxy_common::test_util::unique_temp_dir("jdk-doc-test");
        std::fs::create_dir_all(jdk.join("lib")).unwrap();
        std::fs::write(
            jdk.join("release"),
            "IMPLEMENTOR=\"x\"\nJAVA_VERSION=\"25.0.2\"\n",
        )
        .unwrap();
        let uri = format!(
            "jar:{}!/java.base/java/lang/doc-files/ValueBased.html",
            proxy_common::path_to_file_uri(&jdk.join("lib/src.zip"))
                .strip_prefix("file:")
                .unwrap()
        );
        assert_eq!(
            jdk_online_doc(&uri).as_deref(),
            Some(
                "https://docs.oracle.com/en/java/javase/25/docs/api/\
                 java.base/java/lang/doc-files/ValueBased.html"
            )
        );
        std::fs::remove_dir_all(jdk).unwrap();
    }

    #[test]
    fn parses_jdk_major_versions() {
        assert_eq!(jdk_major_version("JAVA_VERSION=\"21\""), Some(21));
        assert_eq!(jdk_major_version("JAVA_VERSION=\"17.0.9+11\""), Some(17));
        assert_eq!(jdk_major_version("JAVA_VERSION=\"1.8.0_402\""), None);
        assert_eq!(jdk_major_version("OTHER=1"), None);
    }

    #[test]
    fn unresolvable_jar_links_are_unwrapped() {
        let markdown =
            "This is a [value-based](jar:file%3A////missing.zip!/x/{@docRoot}/V.html) class";
        assert_eq!(
            rewrite_markdown(markdown, Path::new("/nonexistent-cache")),
            "This is a value-based class"
        );
    }

    #[test]
    fn labels_with_brackets_survive_unwrapping() {
        let root = Path::new("/nonexistent-cache");
        let markdown = format!(
            "See {} and {} now",
            command_link("`Arrays.sort(int[])`", "jar:///m.jar!/Arrays.class", 1),
            command_link("`int[][]`", "jar:///m.jar!/X.class", 1),
        );
        assert_eq!(
            rewrite_markdown(&markdown, root),
            "See `Arrays.sort(int[])` and `int[][]` now"
        );
    }

    #[test]
    fn brackets_in_code_spans_do_not_swallow_links() {
        let root = Path::new("/nonexistent-cache");
        let markdown = format!(
            "Half-open `[0, n)` per {} and {}.",
            command_link("`Range`", "file:///p/A.java", 4),
            command_link("`List`", "file:///p/B.java", 9),
        );
        assert_eq!(
            rewrite_markdown(&markdown, root),
            "Half-open `[0, n)` per [`Range`](file:///p/A.java#L5) and \
             [`List`](file:///p/B.java#L10)."
        );
        // Also with the code span in an earlier paragraph (like the Javadoc of
        // `Class.descriptorString()`), and with an unresolvable link.
        let markdown = format!(
            "Starts with `[`.\n\nSee {} and {}.",
            command_link("`A`", "file:///p/A.java", 0),
            command_link("`B`", "jar:///missing.jar!/B.class", 0),
        );
        assert_eq!(
            rewrite_markdown(&markdown, root),
            "Starts with `[`.\n\nSee [`A`](file:///p/A.java#L1) and `B`."
        );
        // An unmatched backtick does not hide the links of later paragraphs.
        let markdown = format!(
            "A lone ` tick.\n\nSee {}.",
            command_link("`A`", "file:///p/A.java", 0)
        );
        assert_eq!(
            rewrite_markdown(&markdown, root),
            "A lone ` tick.\n\nSee [`A`](file:///p/A.java#L1)."
        );
        let escaped = r"\[x](command:jetbrains.navigateToLocation?y)";
        assert_eq!(rewrite_markdown(escaped, root), escaped);
    }

    #[test]
    fn destinations_may_contain_balanced_parentheses() {
        let link = parse_link("[v](jar:file:////jdk(21)/lib/src.zip!/V.html) tail", 0).unwrap();
        assert_eq!(link.label, "v");
        assert_eq!(link.destination, "jar:file:////jdk(21)/lib/src.zip!/V.html");
        let markdown =
            "This is a [value-based](jar:file:////jdk(21)/lib/src.zip!/x/{@docRoot}/V.html) class";
        assert_eq!(
            rewrite_markdown(markdown, Path::new("/nonexistent-cache")),
            "This is a value-based class"
        );
    }

    #[test]
    fn only_documentation_fields_are_rewritten() {
        let root = Path::new("/nonexistent-cache");
        let link = command_link("`C`", "file:///p/C.java", 0);
        let mut message = json!({
            "result": {
                "edits": [{ "newText": link }],
                "documentation": { "kind": "markdown", "value": link }
            }
        });
        assert!(rewrite_in(&mut message, root));
        assert_eq!(message["result"]["edits"][0]["newText"], json!(link));
        assert_eq!(
            message["result"]["documentation"]["value"],
            json!("[`C`](file:///p/C.java#L1)")
        );
    }

    #[test]
    fn leaves_other_markdown_untouched() {
        let mut value = json!({ "value": "[docs](https://example.com) plain" });
        assert!(!rewrite_in(&mut value, Path::new("/x")));
        let markdown = "[a](https://e.com) and [b](file:///p/B.java#L2)";
        assert_eq!(rewrite_markdown(markdown, Path::new("/x")), markdown);
    }
}
