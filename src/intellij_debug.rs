//! Prepare IntelliJ launch and attach requests for the Java debugger.
use proxy_common::{
    contract::{DebugTool, IntellijDebugSession, JavaServer, START_INTELLIJ_DEBUG},
    zed_file_uri,
};
use std::path::Path;

use serde::de::DeserializeOwned;
use zed_extension_api::{
    self as zed, Os, StartDebuggingRequestArgumentsRequest as Request, TcpArgumentsTemplate,
    current_platform,
    serde_json::{Map, Value, json},
};

use crate::{
    config::is_absolute_data_directory, debugger::localhost_port, lsp, test_debugger::TestTarget,
};

const DEFAULT_CONSOLE: &str = "integratedTerminal";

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
pub fn start_session(workspace: &str, tool: DebugTool) -> zed::Result<TcpArgumentsTemplate> {
    let root_uri = zed_file_uri(workspace, current_platform().0 == Os::Windows);
    let port = lsp::request_to(
        JavaServer::Intellij,
        workspace,
        START_INTELLIJ_DEBUG,
        json!(IntellijDebugSession {
            workspace_uri: root_uri,
            tool
        }),
    )?;
    Ok(localhost_port(port))
}

/// Complete the Java configuration for the selected JetBrains launcher.
pub fn prepare_config(
    config: Value,
    workspace: &str,
    tool: DebugTool,
    request: Request,
    os: Os,
) -> zed::Result<Value> {
    let Value::Object(mut config) = config else {
        return Err("IntelliJ debug configuration must be a JSON object".into());
    };
    match request {
        Request::Launch => prepare_launch(&mut config, workspace, tool, os)?,
        Request::Attach => prepare_attach(&mut config, tool)?,
    }
    Ok(Value::Object(config))
}

fn prepare_launch(
    config: &mut Map<String, Value>,
    workspace: &str,
    tool: DebugTool,
    os: Os,
) -> zed::Result<()> {
    if let Some(file) = config.remove("mainFile") {
        config.insert("file".into(), file);
    }
    let main_class = normalized_main_class(config)
        .ok_or("Set mainClass to the fully qualified class name for an IntelliJ launch.")?;
    config.insert("mainClass".into(), json!(main_class));
    for key in ["args", "vmArgs"] {
        if config.get(key).is_some_and(Value::is_string) {
            return Err(format!(
                "Use a JSON array of strings for {key} when launching with IntelliJ."
            ));
        }
    }
    config.insert("type".into(), json!(tool.adapter_id()));
    config.insert("tool".into(), json!(tool));
    if tool == DebugTool::Bazel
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

fn prepare_attach(config: &mut Map<String, Value>, tool: DebugTool) -> zed::Result<()> {
    if tool != DebugTool::Java {
        return Err("Gradle and Bazel only support launch. Use a JVM port for attach.".into());
    }
    if !config
        .get("port")
        .and_then(Value::as_u64)
        .is_some_and(|port| (1..=65535).contains(&port))
    {
        return Err("Set port to the JVM's JDWP port (1–65535) for an IntelliJ attach.".into());
    }
    config.insert("type".into(), json!(tool.adapter_id()));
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
    let main = config.get("mainClass")?.as_str()?;
    if !main.trim_matches('.').is_empty() && !main.ends_with('.') {
        return Some(main.trim_start_matches('.').to_owned());
    }
    let path = config.get("file")?.as_str()?.rsplit(['/', '\\']).next()?;
    let stem = Path::new(path).file_stem()?.to_str()?;
    Some(format!("{}{stem}", main.trim_start_matches('.')))
}

/// Where a gutter test button points, as filled in by the debug locator.
#[derive(Debug, PartialEq, Eq)]
struct GutterTest {
    file: String,
    /// 0-based line of the test method or class name.
    line: Option<u64>,
    /// `TEST` (method) or `SUITE` (class), as in the server's test nodes.
    kind: &'static str,
    name: String,
}

impl GutterTest {
    fn from_config(target: &Value) -> zed::Result<Self> {
        let fields: TestTarget = serde_json::from_value(target.clone())
            .map_err(|error| format!("Invalid Java test target: {error}"))?;
        let line = target
            .get("row")
            .map(|row| {
                row.as_str()
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .and_then(|n| n.checked_sub(1))
                    .ok_or_else(|| format!("Invalid gutter test row: {row}"))
            })
            .transpose()?;
        let (kind, name) = match fields.method {
            Some(method) => ("TEST", method),
            None => ("SUITE", fields.class_name),
        };
        Ok(Self {
            file: fields.file,
            line,
            kind,
            name,
        })
    }
}

/// If `config` is a gutter test target (`testTarget`), resolve it through the
/// server into a concrete launch configuration; otherwise return it as is.
pub fn resolve_gutter_test(config: Value, workspace: &str) -> zed::Result<Value> {
    let Some(target) = config.get("testTarget") else {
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
        format!("Could not identify a single IntelliJ test \"{}\" in {}. Set testTarget.row to its line.", test.name, test.file)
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
    if let Some(line) = test.line {
        let by_line = of_kind()
            .filter_map(|node| {
                let (start, end) = (line_of(node, "start")?, line_of(node, "end")?);
                (start..=end).contains(&line).then(|| (end - start, node))
            })
            .min_by_key(|(span, _)| *span);
        if let Some((_, node)) = by_line {
            return Some(node);
        }
    }
    let mut by_name = of_kind().filter(|node| {
        node["displayName"]
            .as_str()
            .is_some_and(|name| name.strip_suffix("()").unwrap_or(name) == test.name)
    });
    let node = by_name.next()?;
    by_name.next().is_none().then_some(node)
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
    fn prepare(config: Value, tool: DebugTool) -> zed::Result<Value> {
        let request = match config["request"].as_str() {
            Some("attach") => Request::Attach,
            _ => Request::Launch,
        };
        prepare_config(config, "/p", tool, request, Os::Linux)
    }

    #[test]
    fn launch_defaults_mirror_the_vscode_client() {
        let config = prepare(
            json!({ "request": "launch", "mainClass": "example.App", "cwd": "sub" }),
            DebugTool::Java,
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
    fn gradle_and_bazel_forward_tool_args() {
        let gradle = prepare(
            json!({
                "request": "launch", "mainClass": "a.B",
                "toolArgs": ["--offline"], "console": "internalConsole"
            }),
            DebugTool::Gradle,
        )
        .unwrap();
        assert_eq!(gradle["type"], json!("intellij_gradle"));
        assert_eq!(gradle["tool"], json!("gradle"));
        assert_eq!(gradle["toolArgs"], json!(["--offline"]));
        assert_eq!(gradle["console"], json!("internalConsole"));

        let bazel = prepare(
            json!({
                "request": "launch", "mainClass": "a.B",
                "target": "//app:main", "toolArgs": ["--config=dbg"]
            }),
            DebugTool::Bazel,
        )
        .unwrap();
        assert_eq!(bazel["type"], json!("intellij_bazel"));
        assert_eq!(bazel["projectPath"], json!("//app:main"));
        assert_eq!(bazel["toolArgs"], json!(["--config=dbg"]));
    }

    #[test]
    fn attach_requires_a_port() {
        let attach = json!({ "request": "attach", "port": 5005 });
        let config = prepare(attach.clone(), DebugTool::Java).unwrap();
        assert_eq!(config["hostName"], json!("localhost"));
        assert_eq!(config["type"], json!(DebugTool::Java.adapter_id()));
        assert!(prepare(json!({ "request": "attach" }), DebugTool::Java).is_err());
        // Only the JVM debugger attaches.
        assert!(prepare(attach, DebugTool::Gradle).is_err());
    }

    #[test]
    fn invalid_configurations_are_rejected() {
        assert!(prepare(json!({ "request": "launch" }), DebugTool::Java).is_err());
        assert!(prepare(json!([]), DebugTool::Java).is_err());
        let file_only = json!({ "request": "launch", "mainFile": "/p/src/pkg/App.java" });
        assert!(
            prepare(file_only, DebugTool::Java)
                .unwrap_err()
                .contains("mainClass")
        );
        let quoted = json!({ "request": "launch", "mainClass": "A", "args": "--foo bar" });
        assert!(
            prepare(quoted, DebugTool::Java)
                .unwrap_err()
                .contains("args")
        );
    }

    #[test]
    fn gutter_main_classes_are_normalized() {
        let main = |main_class: &str| {
            prepare(json!({ "request": "launch", "mainClass": main_class, "mainFile": "/p/src/Hello.java" }), DebugTool::Java)
            .unwrap()["mainClass"]
                .clone()
        };
        assert_eq!(main("example.App"), json!("example.App"));
        assert_eq!(main(".App"), json!("App"));
        assert_eq!(main("."), json!("Hello"));
        assert_eq!(main(""), json!("Hello"));
        assert_eq!(main("example."), json!("example.Hello"));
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
            line: Some(line),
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
            "file": "/p/AppTest.java", "row": "15", "className": "AppTest", "method": "subtracts"
        }))
        .unwrap();
        assert_eq!(test, target("TEST", 14, "subtracts"));
        let class =
            GutterTest::from_config(&json!({ "file": "f", "className": "AppTest" })).unwrap();
        assert_eq!(class.line, None);
        assert_eq!(pick_test_node(&nodes(), &class).unwrap()["id"], "suite");
        assert!(
            GutterTest::from_config(
                &json!({ "file": "f", "row": "x", "className":"C","method":"n" })
            )
            .is_err()
        );
        assert!(
            GutterTest::from_config(&json!({ "file": "f", "row": "1", "method":null })).is_err()
        );
    }

    #[test]
    fn saved_test_targets_with_ambiguous_names_require_a_row() {
        let test =
            GutterTest::from_config(&json!({ "file": "f", "className": "C", "method": "same" }))
                .unwrap();
        let nodes = json!([
            {"kind": "TEST", "displayName": "same()"},
            {"kind": "TEST", "displayName": "same()"}
        ]);
        assert!(pick_test_node(&nodes, &test).is_none());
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
            DebugTool::Java,
            Request::Launch,
            Os::Windows,
        )
        .unwrap();
        assert_eq!(config["cwd"], json!(r"C:\work"));
    }
}
