//! Debugging through the IntelliJ language server.
//!
//! intellij-server embeds IntelliJ's JVM debugger behind the Debug Adapter
//! Protocol: `workspace/executeCommand "start_debug_server" [<workspace URI>]`
//! returns a TCP port speaking DAP. Each IntelliJ debug adapter asks the
//! server (through the proxy's HTTP side channel) for that port and hands Zed
//! the configuration, shaped like the official VS Code client does
//! (`registerDapServer`, `toLaunchArguments`, `withConsoleDefaults`):
//!
//! - the adapter (`intellij_jvm`, `intellij_gradle`, `intellij_bazel`) is
//!   the debug type and selects the `tool` (`java`, `gradle`, `bazel`);
//!   `gradleArgs`/`bazelArgs` become `toolArgs`, and a Bazel `target`
//!   becomes `projectPath`;
//! - `console` defaults to `integratedTerminal`;
//! - a relative `cwd` is resolved against the worktree root.
//!
//! Gutter actions: the main-method button sends `mainClass` (built from the
//! runnable's package and class captures) plus `file`. The test buttons send
//! a `zedTest` target (file, row, kind, name); at launch it is resolved the way
//! the VS Code client's test runner does: `intellij.jvm.discoverTestsInFile`
//! finds the test node, `intellij.build` compiles test scope, and
//! `intellij.jvm.resolveTestLaunch` returns the runner's main class, arguments
//! and runtime class path (`configOf`).

use proxy_common::{contract::JavaServer, zed_file_uri};
use std::path::Path;

use serde::de::DeserializeOwned;
use zed_extension_api::{
    self as zed, Os, StartDebuggingRequestArgumentsRequest as Request, TcpArgumentsTemplate,
    current_platform,
    serde_json::{Map, Value, json},
};

use crate::{config::is_absolute_data_directory, debugger::localhost_port, lsp};

/// The plain JVM debug adapter (gutter actions use it).
pub const JVM_ADAPTER: &str = "intellij_jvm";

/// Debug adapters in `extension.toml`. Zed sends the adapter name as the DAP
/// `adapterID`, and the server selects its launcher by that id, so the names
/// must be the server's own debug types (as in the VS Code extension).
const ADAPTERS: &[&str] = &[JVM_ADAPTER, "intellij_gradle", "intellij_bazel"];

const DEFAULT_CONSOLE: &str = "integratedTerminal";

pub fn is_intellij_adapter(name: &str) -> bool {
    ADAPTERS.contains(&name)
}

/// `workspace/executeCommand` on the IntelliJ server running for `workspace`.
fn execute_command<T: DeserializeOwned>(
    workspace: &str,
    command: &str,
    argument: Value,
) -> zed::Result<T> {
    lsp::execute_command(
        JavaServer::Intellij,
        workspace,
        command,
        Some(json!([argument])),
    )
    .map_err(|err| format!("IntelliJ `{command}` failed: {err}"))
}

/// Ask the IntelliJ server running for `workspace` to start a DAP server.
pub fn start_session(workspace: &str) -> zed::Result<TcpArgumentsTemplate> {
    let root_uri = zed_file_uri(workspace, current_platform().0 == Os::Windows);
    let port = execute_command(workspace, "start_debug_server", json!(root_uri))?;
    Ok(localhost_port(port))
}

/// Complete a debug configuration for one of [`ADAPTERS`]; `request` is the
/// already validated `request` field.
pub fn prepare_config(
    config: Value,
    workspace: &str,
    adapter: &str,
    request: Request,
    os: Os,
) -> zed::Result<Value> {
    let Value::Object(mut config) = config else {
        return Err("IntelliJ debug configuration must be a JSON object".into());
    };
    match request {
        Request::Launch => prepare_launch(&mut config, workspace, adapter, os)?,
        Request::Attach => prepare_attach(&mut config, adapter)?,
    }
    Ok(Value::Object(config))
}

fn prepare_launch(
    config: &mut Map<String, Value>,
    workspace: &str,
    adapter: &str,
    os: Os,
) -> zed::Result<()> {
    if let Some(main_class) = normalized_main_class(config) {
        config.insert("mainClass".into(), json!(main_class));
    }
    if config
        .get("mainClass")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err("The IntelliJ \"launch\" configuration requires \"mainClass\"".into());
    }
    // The VS Code client's `tool` for each debug type (`TOOL_BY_DEBUG_TYPE`)
    // and the setting holding that tool's arguments.
    let (tool, tool_args) = match adapter {
        "intellij_gradle" => ("gradle", Some("gradleArgs")),
        "intellij_bazel" => ("bazel", Some("bazelArgs")),
        _ => ("java", None),
    };
    config.insert("type".into(), json!(adapter));
    config.insert("tool".into(), json!(tool));
    if let Some(args) = tool_args.and_then(|key| config.get(key)).cloned() {
        config.insert("toolArgs".into(), args);
    }
    if tool == "bazel"
        && let Some(target) = config.get("target").cloned()
    {
        config.insert("projectPath".into(), target);
    }
    config
        .entry("console")
        .or_insert_with(|| json!(DEFAULT_CONSOLE));
    if let Some(cwd) = config.get("cwd").and_then(Value::as_str)
        && !is_absolute_data_directory(cwd, os)
    {
        let resolved = Path::new(workspace).join(cwd);
        config.insert("cwd".into(), json!(resolved.to_string_lossy()));
    }
    Ok(())
}

fn prepare_attach(config: &mut Map<String, Value>, adapter: &str) -> zed::Result<()> {
    if adapter != JVM_ADAPTER {
        return Err(format!(
            "`{adapter}` only launches; attach with the `{JVM_ADAPTER}` adapter"
        ));
    }
    if !config.get("port").is_some_and(Value::is_u64) {
        return Err("The IntelliJ \"attach\" configuration requires \"port\"".into());
    }
    config.insert("type".into(), json!(adapter));
    config
        .entry("hostName")
        .or_insert_with(|| json!("localhost"));
    Ok(())
}

/// Gutter main-method configs are built from optional captures
/// (`<package>.<Class>`), so the package or class may be empty: trim the
/// stray dots, and fall back to the file stem for Java's implicitly declared
/// classes (a top-level `void main()` without a class).
fn normalized_main_class(config: &Map<String, Value>) -> Option<String> {
    let main_class = config.get("mainClass")?.as_str()?.trim_matches('.');
    if !main_class.is_empty() && !main_class.ends_with('.') {
        return Some(main_class.to_string());
    }
    let file = config.get("file")?.as_str()?;
    let stem = Path::new(file).file_stem()?.to_str()?;
    Some(stem.to_string())
}

/// Where a gutter test button points, as filled in by the debug locator.
#[derive(Debug, PartialEq, Eq)]
struct GutterTest {
    file: String,
    /// 0-based line of the test method or class name.
    line: u64,
    /// `TEST` (method) or `SUITE` (class), as in the server's test nodes.
    kind: &'static str,
    name: String,
}

impl GutterTest {
    fn from_config(target: &Value) -> zed::Result<Self> {
        let field = |key: &str| {
            target
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("Gutter test target is missing \"{key}\""))
        };
        let row: u64 = field("row")?
            .trim()
            .parse()
            .map_err(|err| format!("Gutter test target has an invalid row: {err}"))?;
        let kind = match field("kind")?.as_str() {
            "method" => "TEST",
            "class" => "SUITE",
            other => return Err(format!("Unknown gutter test kind \"{other}\"")),
        };
        Ok(Self {
            file: field("file")?,
            line: row.saturating_sub(1),
            kind,
            name: field("name")?,
        })
    }
}

/// If `config` is a gutter test target (`zedTest`), resolve it through the
/// server into a concrete launch configuration; otherwise return it as is.
pub fn resolve_gutter_test(config: Value, workspace: &str) -> zed::Result<Value> {
    let Some(target) = config.get("zedTest") else {
        return Ok(config);
    };
    let test = GutterTest::from_config(target)?;
    let file_uri = zed_file_uri(&test.file, current_platform().0 == Os::Windows);
    let command =
        |command: &str, argument: Value| execute_command::<Value>(workspace, command, argument);

    let nodes = command(
        "intellij.jvm.discoverTestsInFile",
        json!({ "uri": file_uri }),
    )?;
    let node = pick_test_node(&nodes, &test).ok_or_else(|| {
        format!(
            "The IntelliJ server found no test \"{}\" at line {} of {}",
            test.name,
            test.line + 1,
            test.file
        )
    })?;

    let build = command(
        "intellij.build",
        json!({ "uri": file_uri, "testScope": true, "buildId": "zed-test-build" }),
    )?;
    if build
        .get("exitCode")
        .and_then(Value::as_i64)
        .is_some_and(|code| code != 0)
    {
        return Err("Compilation failed; see the IntelliJ language server log".into());
    }

    let launches = command(
        "intellij.jvm.resolveTestLaunch",
        json!({ "testIds": [node["id"]], "uniqueIds": [], "tags": [] }),
    )?;
    let launch = launches
        .as_array()
        .and_then(|launches| launches.first())
        .ok_or("The IntelliJ server found no way to run this test")?;
    Ok(test_launch_config(launch, &config, &test.file))
}

/// The innermost test node of the requested kind whose range contains the
/// gutter line; falls back to a node of that kind whose name matches.
fn pick_test_node<'a>(nodes: &'a Value, test: &GutterTest) -> Option<&'a Value> {
    let nodes = nodes.as_array()?;
    let of_kind = || {
        nodes
            .iter()
            .filter(|node| node.get("kind").and_then(Value::as_str) == Some(test.kind))
    };
    let line_of = |node: &Value, end: &str| {
        node.pointer(&format!("/range/{end}/line"))
            .and_then(Value::as_u64)
    };
    of_kind()
        .filter_map(|node| {
            let (start, end) = (line_of(node, "start")?, line_of(node, "end")?);
            (start <= test.line && test.line <= end).then_some((end - start, node))
        })
        .min_by_key(|(span, _)| *span)
        .map(|(_, node)| node)
        .or_else(|| {
            of_kind().find(|node| {
                node.get("displayName")
                    .and_then(Value::as_str)
                    .is_some_and(|name| {
                        name == test.name || name.strip_suffix("()") == Some(test.name.as_str())
                    })
            })
        })
}

/// Shape a `resolveTestLaunch` result into a launch configuration, like the
/// VS Code client's `configOf`; user-provided `vmArgs`/`env`/`cwd` carry over.
fn test_launch_config(launch: &Value, config: &Value, file: &str) -> Value {
    let mut out = json!({
        "request": "launch",
        // Output arrives as DAP output events (the VS Code runner uses "none").
        "console": "internalConsole",
        "mainClass": launch["mainClass"],
        "file": launch.get("file").filter(|file| file.is_string()).cloned().unwrap_or(json!(file)),
        "args": launch.get("args").cloned().unwrap_or(json!([])),
        "additionalClassPaths": launch.get("runtimeClasspath").cloned().unwrap_or(json!([])),
        "additionalModulePaths": launch.get("runtimeModulePath").cloned().unwrap_or(json!([])),
    });
    for key in ["vmArgs", "env", "cwd", "javaExec", "console", "stepFilters"] {
        if let Some(value) = config.get(key) {
            out[key] = value.clone();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `prepare_config` with the request kind taken from the config, as
    /// `java.rs` does.
    fn prepare(config: Value, adapter: &str) -> zed::Result<Value> {
        let request = match config["request"].as_str() {
            Some("attach") => Request::Attach,
            _ => Request::Launch,
        };
        prepare_config(config, "/p", adapter, request, Os::Linux)
    }

    #[test]
    fn launch_defaults_mirror_the_vscode_client() {
        let config = prepare(
            json!({ "request": "launch", "mainClass": "example.App", "cwd": "sub" }),
            JVM_ADAPTER,
        )
        .unwrap();
        assert_eq!(
            config,
            json!({
                "request": "launch",
                "mainClass": "example.App",
                "cwd": "/p/sub",
                "tool": "java",
                "type": "intellij_jvm",
                "console": "integratedTerminal"
            })
        );
    }

    #[test]
    fn build_tools_map_their_arguments() {
        let gradle = prepare(
            json!({
                "request": "launch", "mainClass": "a.B",
                "gradleArgs": ["--offline"], "console": "internalConsole"
            }),
            "intellij_gradle",
        )
        .unwrap();
        assert_eq!(gradle["type"], json!("intellij_gradle"));
        assert_eq!(gradle["tool"], json!("gradle"));
        assert_eq!(gradle["toolArgs"], json!(["--offline"]));
        assert_eq!(gradle["console"], json!("internalConsole"));

        let bazel = prepare(
            json!({
                "request": "launch", "mainClass": "a.B",
                "target": "//app:main", "bazelArgs": ["--config=dbg"]
            }),
            "intellij_bazel",
        )
        .unwrap();
        assert_eq!(bazel["type"], json!("intellij_bazel"));
        assert_eq!(bazel["projectPath"], json!("//app:main"));
        assert_eq!(bazel["toolArgs"], json!(["--config=dbg"]));
    }

    #[test]
    fn attach_requires_a_port() {
        let attach = json!({ "request": "attach", "port": 5005 });
        let config = prepare(attach.clone(), JVM_ADAPTER).unwrap();
        assert_eq!(config["hostName"], json!("localhost"));
        assert_eq!(config["type"], json!(JVM_ADAPTER));
        assert!(prepare(json!({ "request": "attach" }), JVM_ADAPTER).is_err());
        // Only the JVM debugger attaches.
        assert!(prepare(attach, "intellij_gradle").is_err());
    }

    #[test]
    fn invalid_configurations_are_rejected() {
        assert!(prepare(json!({ "request": "launch" }), JVM_ADAPTER).is_err());
        assert!(prepare(json!([]), JVM_ADAPTER).is_err());
    }

    #[test]
    fn gutter_main_classes_are_normalized() {
        let main = |main_class: &str| {
            prepare(json!({ "request": "launch", "mainClass": main_class, "file": "/p/src/Hello.java" }), JVM_ADAPTER)
            .unwrap()["mainClass"]
                .clone()
        };
        assert_eq!(main("example.App"), json!("example.App"));
        assert_eq!(main(".App"), json!("App"));
        assert_eq!(main("."), json!("Hello"));
        assert_eq!(main(""), json!("Hello"));
    }

    fn nodes() -> Value {
        let node = |id: &str, kind: &str, name: &str, start: u64, end: u64| {
            json!({
                "id": id, "kind": kind, "displayName": name,
                "range": { "start": { "line": start }, "end": { "line": end } }
            })
        };
        json!([
            node("suite", "SUITE", "AppTest", 4, 30),
            node("a", "TEST", "adds()", 8, 12),
            node("b", "TEST", "subtracts()", 14, 18),
            node("nested", "SUITE", "Nested", 20, 29),
            node("c", "TEST", "inner()", 22, 25),
        ])
    }

    fn target(kind: &'static str, line: u64, name: &str) -> GutterTest {
        GutterTest {
            file: "/p/AppTest.java".into(),
            line,
            kind,
            name: name.into(),
        }
    }

    #[test]
    fn gutter_tests_match_the_innermost_node_on_their_line() {
        let nodes = nodes();
        let id = |test: GutterTest| pick_test_node(&nodes, &test).map(|node| node["id"].clone());
        assert_eq!(id(target("TEST", 15, "subtracts")), Some(json!("b")));
        assert_eq!(id(target("SUITE", 20, "Nested")), Some(json!("nested")));
        assert_eq!(id(target("SUITE", 4, "AppTest")), Some(json!("suite")));
        // Off-range: fall back to the display name.
        assert_eq!(id(target("TEST", 99, "inner")), Some(json!("c")));
        assert_eq!(id(target("TEST", 99, "missing")), None);
    }

    #[test]
    fn gutter_targets_parse_rows_as_one_based() {
        let test = GutterTest::from_config(&json!({
            "file": "/p/AppTest.java", "row": "15", "kind": "method", "name": "subtracts"
        }))
        .unwrap();
        assert_eq!(test, target("TEST", 14, "subtracts"));
        assert!(
            GutterTest::from_config(
                &json!({ "file": "f", "row": "x", "kind": "method", "name": "n" })
            )
            .is_err()
        );
        assert!(
            GutterTest::from_config(
                &json!({ "file": "f", "row": "1", "kind": "other", "name": "n" })
            )
            .is_err()
        );
    }

    #[test]
    fn test_launches_follow_the_vscode_runner() {
        let launch = json!({
            "mainClass": "com.intellij.rt.junit.JUnitStarter",
            "args": ["-ideVersion5", "example.AppTest,adds"],
            "runtimeClasspath": ["/p/build/classes", "/libs/junit.jar"]
        });
        let config = test_launch_config(&launch, &json!({ "vmArgs": ["-ea"] }), "/p/AppTest.java");
        assert_eq!(
            config,
            json!({
                "request": "launch",
                "console": "internalConsole",
                "mainClass": "com.intellij.rt.junit.JUnitStarter",
                "file": "/p/AppTest.java",
                "args": ["-ideVersion5", "example.AppTest,adds"],
                "additionalClassPaths": ["/p/build/classes", "/libs/junit.jar"],
                "additionalModulePaths": [],
                "vmArgs": ["-ea"]
            })
        );
    }

    #[test]
    fn absolute_cwd_is_kept() {
        let config = prepare_config(
            json!({ "request": "launch", "mainClass": "a.B", "cwd": r"C:\work" }),
            "/p",
            JVM_ADAPTER,
            Request::Launch,
            Os::Windows,
        )
        .unwrap();
        assert_eq!(config["cwd"], json!(r"C:\work"));
    }
}
