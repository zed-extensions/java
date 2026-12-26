//! `workspace/configuration` shaping for the IntelliJ server.
//!
//! The server pulls VS Code-style dotted sections (observed:
//! `jetbrains.java` on every inlay-hint pass). VS Code answers with the nested
//! object under that dotted path, filled with the defaults the extension
//! declares in its `package.json`. Zed instead looks the section up as a
//! *literal key* in the object we return (`config.get("jetbrains.java")`), so
//! this module:
//!
//! 1. starts from the VS Code extension's defaults,
//! 2. merges the user's `lsp.intellij.settings`, accepting both dotted
//!    (`"intellij.buildTool": "gradle"`) and nested (`{"intellij": {...}}`) keys,
//! 3. adds a flat alias for every dotted path so each requested section
//!    resolves directly.

use zed_extension_api::serde_json::{Map, Value, json};

/// Maximum depth of dotted section aliases generated from the settings tree.
const MAX_SECTION_DEPTH: usize = 6;

/// Defaults from the `JetBrains/intellij-server` VS Code extension's
/// `contributes.configuration`.
fn defaults() -> Value {
    json!({
        "jetbrains": {
            "java": {
                "hints": {
                    "collapse complex types": true,
                    "settings": { "method parameter": true },
                    "types": { "local variable": true, "call chain": true }
                },
                "settings": {
                    "types": { "lambda parameter": true }
                }
            }
        },
        "intellij": {
            "completion": { "caseSensitivity": "firstLetter" }
        }
    })
}

/// Build the value returned from `language_server_workspace_configuration`.
pub fn workspace_configuration(user_settings: Option<Value>) -> Value {
    let mut tree = defaults();
    if let Some(user) = user_settings {
        deep_merge(&mut tree, expand_dotted_keys(user));
    }
    add_section_aliases(tree)
}

/// Turn top-level `{"a.b.c": 1}` into `{"a": {"b": {"c": 1}}}`, merging with
/// any nested form of the same path. Like VS Code settings, only setting
/// *names* are dotted; keys inside a setting's value (e.g. URIs in a map) are
/// kept verbatim.
pub fn expand_dotted_keys(value: Value) -> Value {
    let Value::Object(map) = value else {
        return value;
    };
    let mut out = Value::Object(Map::new());
    for (key, child) in map {
        let nested = key
            .split('.')
            .rev()
            .fold(child, |acc, segment| json!({ segment: acc }));
        deep_merge(&mut out, nested);
    }
    out
}

/// Merge `overlay` into `base`; objects merge recursively, anything else in
/// `overlay` replaces the value in `base`.
fn deep_merge(base: &mut Value, overlay: Value) {
    match (base, overlay) {
        (Value::Object(base), Value::Object(overlay)) => {
            for (key, value) in overlay {
                match base.get_mut(&key) {
                    Some(existing) => deep_merge(existing, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (base, overlay) => *base = overlay,
    }
}

/// Add a root-level `"a.b"` key for every nested path `a → b` (up to
/// [`MAX_SECTION_DEPTH`]), pointing at the same subtree.
fn add_section_aliases(tree: Value) -> Value {
    let Value::Object(mut root) = tree else {
        return tree;
    };
    let mut aliases = Vec::new();
    for (key, child) in &root {
        collect_aliases(key, child, 1, &mut aliases);
    }
    for (path, value) in aliases {
        root.entry(path).or_insert(value);
    }
    Value::Object(root)
}

fn collect_aliases(prefix: &str, value: &Value, depth: usize, out: &mut Vec<(String, Value)>) {
    if depth >= MAX_SECTION_DEPTH {
        return;
    }
    let Value::Object(map) = value else {
        return;
    };
    for (key, child) in map {
        let path = format!("{prefix}.{key}");
        out.push((path.clone(), child.clone()));
        collect_aliases(&path, child, depth + 1, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_answer_the_jetbrains_java_section() {
        let config = workspace_configuration(None);
        assert_eq!(
            config["jetbrains.java"]["hints"]["types"]["local variable"],
            json!(true)
        );
        assert_eq!(
            config["intellij.completion"]["caseSensitivity"],
            json!("firstLetter")
        );
    }

    #[test]
    fn dotted_user_keys_override_defaults() {
        let config = workspace_configuration(Some(json!({
            "jetbrains.java.hints.types.local variable": false,
            "intellij.buildTool": "gradle",
        })));
        assert_eq!(
            config["jetbrains.java"]["hints"]["types"]["local variable"],
            json!(false)
        );
        // Untouched siblings keep their defaults.
        assert_eq!(
            config["jetbrains.java"]["hints"]["types"]["call chain"],
            json!(true)
        );
        assert_eq!(config["intellij"]["buildTool"], json!("gradle"));
        assert_eq!(config["intellij.buildTool"], json!("gradle"));
    }

    #[test]
    fn nested_user_keys_are_equivalent_to_dotted() {
        let dotted = workspace_configuration(Some(json!({ "intellij.projects": ["a"] })));
        let nested = workspace_configuration(Some(json!({ "intellij": { "projects": ["a"] } })));
        assert_eq!(dotted, nested);
    }

    #[test]
    fn keys_inside_setting_values_are_not_split() {
        let config = workspace_configuration(Some(json!({
            "intellij.buildTools": { "file:///p/a.b": "maven" }
        })));
        assert_eq!(
            config["intellij"]["buildTools"]["file:///p/a.b"],
            json!("maven")
        );
    }

    #[test]
    fn extension_keys_pass_through_unchanged() {
        let config = workspace_configuration(Some(json!({ "accept_eula": true })));
        assert_eq!(config["accept_eula"], json!(true));
    }
}
