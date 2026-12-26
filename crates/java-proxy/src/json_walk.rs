//! Rewriting string fields anywhere in an LSP message.

use serde_json::Value;

/// JSON keys whose string values are document URIs (`Location.uri`,
/// `LocationLink.targetUri`, `TextDocumentIdentifier.uri`, …).
pub const URI_KEYS: &[&str] = &["uri", "targetUri"];

/// Apply `rewrite` to string values (or arrays of strings) stored under any
/// of `keys`, anywhere in `value`. Visits everything; returns whether
/// anything changed.
pub fn rewrite_fields(
    value: &mut Value,
    keys: &[&str],
    rewrite: &mut impl FnMut(&str) -> Option<String>,
) -> bool {
    let mut changed = false;
    visit_field_strings(value, keys, &mut |text| {
        changed |= replace_string(text, rewrite);
    });
    changed
}

/// Visit selected string fields and the direct string elements of selected arrays.
pub fn visit_field_strings<'a>(
    value: &'a mut Value,
    keys: &[&str],
    visit: &mut impl FnMut(&'a mut String),
) {
    match value {
        Value::Array(items) => {
            for item in items {
                visit_field_strings(item, keys, visit);
            }
        }
        Value::Object(fields) => {
            for (key, value) in fields {
                let selected = keys.contains(&key.as_str());
                let items = match value {
                    Value::Array(items) => items.as_mut_slice(),
                    value => std::slice::from_mut(value),
                };
                for item in items {
                    match item {
                        Value::String(text) => {
                            if selected {
                                visit(text);
                            }
                        }
                        _ => visit_field_strings(item, keys, visit),
                    }
                }
            }
        }
        _ => {}
    }
}

/// Replace `text` with `rewrite(text)` if that returns something.
pub fn replace_string(text: &mut String, rewrite: &mut impl FnMut(&str) -> Option<String>) -> bool {
    match rewrite(text) {
        Some(new_text) => {
            *text = new_text;
            true
        }
        None => false,
    }
}
