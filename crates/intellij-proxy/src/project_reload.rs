//! Import the project again without restarting the server.
//!
//! The server imports the project again when it gets `intellij/reloadWorkspace`
//! with the `initializationOptions` of `initialize`, which is what JetBrains'
//! VS Code extension sends for "Reload Workspace". It answers when the import
//! and the indexing are done, with `null` also when the import failed. How
//! the import ended is in `intellij/workspaceImportState`, which the server
//! sends before the answer.
//!
//! Zed has no command for a reload, so the proxy offers it as a code action
//! on the first line of a file, with a command only the proxy knows. The
//! action is added to the server's own answer, so the request itself, its
//! errors and its cancellation stay between the editor and the server. Zed
//! runs a command only when the server declared it, so the proxy adds its
//! command to the `initialize` result in the same way.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Duration,
};

use proxy_common::{
    contains_subslice, encode_lsp, parse_lsp_content, raw_has_id, FrameWriter, PendingResponses,
};
use serde_json::{json, Value};

/// The command of the proxy's code action. The server does not know it.
const COMMAND: &str = "zed.intellij.reloadProject";
const TITLE: &str = "Reload project";
const RELOAD_WORKSPACE: &str = "intellij/reloadWorkspace";
const IMPORT_STATE: &str = "intellij/workspaceImportState";
const CODE_ACTION: &str = "textDocument/codeAction";
const EXECUTE_COMMAND: &str = "workspace/executeCommand";
/// An import downloads dependencies, which can take minutes.
const RELOAD_TIMEOUT: Duration = Duration::from_secs(600);
/// The states of a folder in `intellij/workspaceImportState` that leave it
/// without an import.
const NOT_IMPORTED: [&str; 2] = ["FAILED", "BLOCKED"];
/// LSP `ErrorCodes`: the request was cancelled, by the editor or the server.
const CANCELLED: [i64; 2] = [-32800, -32802];
/// LSP `MessageType`.
const ERROR: u64 = 1;
const WARNING: u64 = 2;
const INFO: u64 = 3;

pub struct ProjectReload {
    server: FrameWriter,
    editor: FrameWriter,
    pending: Arc<PendingResponses>,
    id_prefix: String,
    next_id: AtomicU64,
    /// The options of `initialize`, which a reload sends again.
    options: OnceLock<Value>,
    /// What the server's answers get added, by the id of the editor's request.
    additions: Mutex<HashMap<Value, Addition>>,
    is_reloading: AtomicBool,
    is_import_incomplete: AtomicBool,
}

/// What the proxy adds to an answer of the server.
enum Addition {
    /// Its command, to the `initialize` result.
    Command,
    /// The reload, to the code actions.
    Action,
}

impl ProjectReload {
    pub fn new(
        server: FrameWriter,
        editor: FrameWriter,
        pending: Arc<PendingResponses>,
        owned_id_prefix: &str,
    ) -> Arc<Self> {
        Arc::new(Self {
            server,
            editor,
            pending,
            id_prefix: format!("{owned_id_prefix}reload-"),
            next_id: AtomicU64::new(1),
            options: OnceLock::new(),
            additions: Mutex::default(),
            is_reloading: AtomicBool::new(false),
            is_import_incomplete: AtomicBool::new(false),
        })
    }

    /// Editor → server: look at `raw`; returns whether the proxy answers it
    /// itself, so the server must not get it.
    pub fn intercept(self: &Arc<Self>, raw: &[u8]) -> bool {
        let may_be_initialize =
            self.options.get().is_none() && contains_subslice(raw, b"\"initialize\"");
        let may_concern = may_be_initialize
            || contains_subslice(raw, CODE_ACTION.as_bytes())
            || contains_subslice(raw, COMMAND.as_bytes());
        if !may_concern {
            return false;
        }
        let Some(message) = parse_lsp_content(raw) else {
            return false;
        };
        let Some(id) = message.get("id").cloned() else {
            return false;
        };
        let params = &message["params"];
        match message["method"].as_str() {
            Some("initialize") => {
                let _ = self.options.set(params["initializationOptions"].clone());
                self.add_to_answer(id, Addition::Command);
                false
            }
            Some(CODE_ACTION) if is_offered_for(params) => {
                self.add_to_answer(id, Addition::Action);
                false
            }
            Some(EXECUTE_COMMAND) if params["command"] == COMMAND => {
                let is_first = !self.is_reloading.swap(true, Ordering::Relaxed);
                tokio::spawn(self.clone().run_command(id, is_first));
                true
            }
            _ => false,
        }
    }

    fn add_to_answer(&self, id: Value, addition: Addition) {
        self.additions.lock().unwrap().insert(id, addition);
    }

    /// Server → editor: `raw` as the editor gets it.
    pub fn for_editor(&self, raw: Vec<u8>) -> Vec<u8> {
        let is_reloading = self.is_reloading.load(Ordering::Relaxed);
        if is_reloading && contains_subslice(&raw, IMPORT_STATE.as_bytes()) {
            self.watch_import(&raw);
        }
        self.with_addition(raw)
    }

    /// Keep whether the import that just ended left a folder without one.
    fn watch_import(&self, raw: &[u8]) {
        let Some(message) = parse_lsp_content(raw).filter(|m| m["method"] == IMPORT_STATE) else {
            return;
        };
        let params = &message["params"];
        if params["phase"] != "FINISHED" {
            return;
        }
        let is_incomplete = params["folders"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|folder| folder["status"].as_str())
            .any(|status| NOT_IMPORTED.contains(&status));
        self.is_import_incomplete
            .store(is_incomplete, Ordering::Relaxed);
    }

    /// `raw`, with the proxy's addition when it answers a request that gets
    /// one. An answer with an error stays as it is.
    fn with_addition(&self, raw: Vec<u8>) -> Vec<u8> {
        if self.additions.lock().unwrap().is_empty() || !raw_has_id(&raw) {
            return raw;
        }
        let Some(mut answer) = parse_lsp_content(&raw).filter(|m| m.get("method").is_none()) else {
            return raw;
        };
        let awaited = answer
            .get("id")
            .and_then(|id| self.additions.lock().unwrap().remove(id));
        let Some(addition) = awaited else {
            return raw;
        };
        let is_added = match addition {
            Addition::Command => declare_command(&mut answer),
            Addition::Action => add_action(&mut answer),
        };
        if is_added {
            encode_lsp(&answer).into_bytes()
        } else {
            raw
        }
    }

    /// Answer the editor's command and reload, unless this is not the first
    /// command since the last reload ended.
    async fn run_command(self: Arc<Self>, editor_id: Value, is_first: bool) {
        self.send_to_editor(json!({ "jsonrpc": "2.0", "id": editor_id, "result": null }))
            .await;
        if !is_first {
            self.show(INFO, "The project is already being reloaded.")
                .await;
            return;
        }
        let outcome = self.reload().await;
        self.is_reloading.store(false, Ordering::Relaxed);
        if let Some((kind, text)) = outcome {
            self.show(kind, &text).await;
        }
    }

    /// Ask the server to import the project again; returns what to tell the
    /// user about it, if anything.
    async fn reload(&self) -> Option<(u64, String)> {
        self.is_import_incomplete.store(false, Ordering::Relaxed);
        let params = json!({ "initializationOptions": self.options.get() });
        let sequence = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("{}{sequence}", self.id_prefix).into();
        let response = self
            .pending
            .request(&self.server, id, RELOAD_WORKSPACE, params, RELOAD_TIMEOUT)
            .await
            .unwrap_or_else(|error| json!({ "error": { "message": error.to_string() } }));
        let Some(error) = response.get("error") else {
            return Some(self.import_outcome());
        };
        let is_cancelled = error["code"]
            .as_i64()
            .is_some_and(|code| CANCELLED.contains(&code));
        if is_cancelled {
            return None;
        }
        let reason = error["message"].as_str().unwrap_or("unknown error");
        // Zed renders the message as Markdown, so the server's text goes into
        // a code block, without the backticks that could end the block.
        let reason = reason.lines().next().unwrap_or_default().replace('`', "'");
        Some((
            ERROR,
            format!("Reloading the project failed:\n```\n{reason}\n```"),
        ))
    }

    fn import_outcome(&self) -> (u64, String) {
        if self.is_import_incomplete.load(Ordering::Relaxed) {
            let text = "The project was reloaded, but not all of it was imported. The server's \
                        log may say why (dev: open language server logs).";
            (WARNING, text.into())
        } else {
            (INFO, "Project reloaded.".into())
        }
    }

    async fn show(&self, kind: u64, text: &str) {
        self.send_to_editor(json!({
            "jsonrpc": "2.0",
            "method": "window/showMessage",
            "params": { "type": kind, "message": text }
        }))
        .await;
    }

    /// The editor is gone when this fails, and the proxy ends with it.
    async fn send_to_editor(&self, message: Value) {
        let _ = self.editor.send_value(&message).await;
    }
}

/// Whether a `textDocument/codeAction` request gets the reload: on the first
/// line, and not when it asks for some kinds only (`context.only`, as on
/// save), because the reload has no kind.
fn is_offered_for(params: &Value) -> bool {
    params.pointer("/range/start/line").and_then(Value::as_u64) == Some(0)
        && params.pointer("/context/only").is_none()
}

/// Add the reload to the code actions of `answer`; returns whether it has a
/// result to add it to.
fn add_action(answer: &mut Value) -> bool {
    let action = json!({
        "title": TITLE,
        "command": { "title": TITLE, "command": COMMAND }
    });
    match answer.get_mut("result") {
        Some(Value::Array(actions)) => actions.push(action),
        Some(result @ Value::Null) => *result = json!([action]),
        _ => return false,
    }
    true
}

/// Add the proxy's command to those of an `initialize` result; returns
/// whether `answer` is such a result.
fn declare_command(answer: &mut Value) -> bool {
    let commands = answer
        .pointer_mut("/result/capabilities")
        .and_then(Value::as_object_mut)
        .map(|capabilities| {
            capabilities
                .entry("executeCommandProvider")
                .or_insert_with(|| json!({}))
        })
        .and_then(Value::as_object_mut)
        .map(|provider| provider.entry("commands").or_insert_with(|| json!([])))
        .and_then(Value::as_array_mut);
    let Some(commands) = commands else {
        return false;
    };
    commands.push(COMMAND.into());
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxy_common::AsyncLspReader;
    use tokio::{
        io::{duplex, DuplexStream},
        time::timeout,
    };

    struct Session {
        reload: Arc<ProjectReload>,
        pending: Arc<PendingResponses>,
        server: AsyncLspReader<DuplexStream>,
        editor: AsyncLspReader<DuplexStream>,
    }

    impl Session {
        fn start() -> Self {
            let (to_server, server) = duplex(1 << 16);
            let (to_editor, editor) = duplex(1 << 16);
            let pending = Arc::new(PendingResponses::new());
            let reload = ProjectReload::new(
                FrameWriter::start(to_server).0,
                FrameWriter::start(to_editor).0,
                pending.clone(),
                "7-proxy-",
            );
            Self {
                reload,
                pending,
                server: AsyncLspReader::new(server),
                editor: AsyncLspReader::new(editor),
            }
        }

        /// Whether the proxy answers the editor's `message` itself.
        fn answers(&self, message: Value) -> bool {
            self.reload.intercept(encode_lsp(&message).as_bytes())
        }

        /// The server's `message` as the editor gets it.
        fn editor_gets(&self, message: &Value) -> Value {
            let raw = self.reload.for_editor(encode_lsp(message).into_bytes());
            parse_lsp_content(&raw).unwrap()
        }

        fn initialize(&self, options: Value) {
            let initialize = request(0, "initialize", json!({ "initializationOptions": options }));
            assert!(!self.answers(initialize));
        }

        /// Run the command as the editor; returns what the server gets.
        async fn run_command(&mut self) -> Value {
            assert!(self.answers(request(3, EXECUTE_COMMAND, json!({ "command": COMMAND }))));
            assert_eq!(next(&mut self.editor).await, result(3, Value::Null));
            next(&mut self.server).await
        }

        /// End the import with `status` and answer the proxy's `reload`.
        fn finish_reload(&self, reload: &Value, status: &str) {
            self.editor_gets(&import_state("FINISHED", status));
            self.answer(reload, json!({ "result": null }));
        }

        /// Answer the proxy's `request` as the server.
        fn answer(&self, request: &Value, mut answer: Value) {
            answer["id"] = request["id"].clone();
            assert!(self.pending.route(&answer));
        }

        async fn shown(&mut self) -> (u64, String) {
            let message = next(&mut self.editor).await;
            assert_eq!(message["method"], "window/showMessage");
            let params = &message["params"];
            (
                params["type"].as_u64().unwrap(),
                params["message"].as_str().unwrap().to_owned(),
            )
        }
    }

    fn request(id: u64, method: &str, params: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    fn result(id: u64, result: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "result": result })
    }

    fn code_action(id: u64, line: u64, context: Value) -> Value {
        let position = json!({ "line": line, "character": 0 });
        request(
            id,
            CODE_ACTION,
            json!({
                "textDocument": { "uri": "file:///project/src/App.java" },
                "range": { "start": position, "end": position },
                "context": context,
            }),
        )
    }

    fn import_state(phase: &str, status: &str) -> Value {
        json!({
            "jsonrpc": "2.0",
            "method": IMPORT_STATE,
            "params": { "phase": phase, "folders": [{ "status": status }] }
        })
    }

    fn reload_action() -> Value {
        json!({ "title": TITLE, "command": { "title": TITLE, "command": COMMAND } })
    }

    async fn next(reader: &mut AsyncLspReader<DuplexStream>) -> Value {
        let raw = timeout(Duration::from_secs(5), reader.read_message())
            .await
            .expect("no message within five seconds");
        parse_lsp_content(&raw.unwrap().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn the_first_line_gets_the_reload_after_the_servers_actions() {
        let session = Session::start();
        let organize = json!({ "title": "Organize imports" });
        assert!(!session.answers(code_action(1, 0, json!({ "diagnostics": [] }))));
        assert!(!session.answers(code_action(2, 0, json!({}))));

        assert_eq!(
            session.editor_gets(&result(1, json!([organize])))["result"],
            json!([organize, reload_action()])
        );
        assert_eq!(
            session.editor_gets(&result(2, Value::Null))["result"],
            json!([reload_action()])
        );
        let again = result(1, json!([organize]));
        assert_eq!(session.editor_gets(&again), again);
    }

    #[tokio::test]
    async fn an_error_of_the_server_stays_as_it_is() {
        let session = Session::start();
        assert!(!session.answers(code_action(1, 0, json!({}))));
        let cancelled = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": { "code": -32800, "message": "cancelled" }
        });

        assert_eq!(session.editor_gets(&cancelled), cancelled);
        let late = result(1, json!([]));
        assert_eq!(session.editor_gets(&late), late);
    }

    #[tokio::test]
    async fn other_requests_are_left_alone() {
        let session = Session::start();
        let on_save = json!({ "only": ["source.organizeImports"] });
        let other_command = request(3, EXECUTE_COMMAND, json!({ "command": "decompile" }));
        let mentions_it = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": { "contentChanges": [{ "text": COMMAND }] }
        });

        assert!(!session.answers(code_action(1, 4, json!({}))));
        assert!(!session.answers(code_action(2, 0, on_save)));
        assert!(!session.answers(other_command));
        assert!(!session.answers(mentions_it));
        for id in 1..=3 {
            let answer = result(id, json!([]));
            assert_eq!(session.editor_gets(&answer), answer);
        }
    }

    #[tokio::test]
    async fn a_request_of_the_server_is_not_taken_for_an_answer() {
        let session = Session::start();
        assert!(!session.answers(code_action(1, 0, json!({}))));
        let create = request(1, "window/workDoneProgress/create", json!({ "token": "t" }));

        assert_eq!(session.editor_gets(&create), create);
        assert_eq!(
            session.editor_gets(&result(1, json!([])))["result"],
            json!([reload_action()])
        );
    }

    #[tokio::test]
    async fn the_command_reloads_with_the_options_of_initialize() {
        let mut session = Session::start();
        let options = json!({ "importInspectionProfile": true });
        session.initialize(options.clone());

        let reload = session.run_command().await;
        assert_eq!(reload["id"], "7-proxy-reload-1");
        assert_eq!(reload["method"], RELOAD_WORKSPACE);
        assert_eq!(
            reload["params"],
            json!({ "initializationOptions": options })
        );
        session.finish_reload(&reload, "SUCCESS");

        assert_eq!(session.shown().await, (INFO, "Project reloaded.".into()));
    }

    #[tokio::test]
    async fn a_reload_that_leaves_a_folder_without_an_import_says_so() {
        let mut session = Session::start();
        session.initialize(json!({}));

        for status in NOT_IMPORTED {
            let reload = session.run_command().await;
            session.editor_gets(&import_state("FINISHED", status));
            session.editor_gets(&import_state("IN_PROGRESS", "SUCCESS"));
            session.answer(&reload, json!({ "result": null }));
            let (kind, text) = session.shown().await;
            assert_eq!(kind, WARNING, "{status}");
            assert!(text.starts_with("The project was reloaded, but not all of it was imported."));
        }

        let reload = session.run_command().await;
        session.finish_reload(&reload, "SUCCESS");
        assert_eq!(session.shown().await.0, INFO);
    }

    #[tokio::test]
    async fn a_refused_reload_is_shown_and_a_cancelled_one_is_not() {
        let mut session = Session::start();
        session.initialize(json!({}));

        let refused = session.run_command().await;
        let error = json!({ "code": -32603, "message": "No `project`\nat Import.kt" });
        session.answer(&refused, json!({ "error": error }));
        let text = "Reloading the project failed:\n```\nNo 'project'\n```";
        assert_eq!(session.shown().await, (ERROR, text.into()));

        for code in CANCELLED {
            let cancelled = session.run_command().await;
            session.answer(
                &cancelled,
                json!({ "error": { "code": code, "message": "" } }),
            );
            // Nothing is shown, so let the reload end before the next command.
            tokio::task::yield_now().await;
        }
        let after = session.run_command().await;
        session.finish_reload(&after, "SUCCESS");
        assert_eq!(session.shown().await.0, INFO);
    }

    #[tokio::test]
    async fn a_second_command_does_not_reload_while_one_runs() {
        let mut session = Session::start();
        session.initialize(json!({}));
        let reload = session.run_command().await;

        assert!(session.answers(request(5, EXECUTE_COMMAND, json!({ "command": COMMAND }))));
        assert_eq!(next(&mut session.editor).await, result(5, Value::Null));
        let already = "The project is already being reloaded.";
        assert_eq!(session.shown().await, (INFO, already.into()));

        session.finish_reload(&reload, "SUCCESS");
        assert_eq!(session.shown().await.0, INFO);
        assert!(!session.pending.has_owned_ids());
    }

    #[tokio::test]
    async fn the_command_is_declared_in_the_initialize_result() {
        let session = Session::start();
        let capabilities = |capabilities: Value| result(0, json!({ "capabilities": capabilities }));
        let provider = json!({ "executeCommandProvider": { "commands": ["decompile"] } });
        let before = capabilities(provider.clone());
        assert_eq!(session.editor_gets(&before), before);

        session.initialize(json!({}));
        let declared = session.editor_gets(&capabilities(provider));
        assert_eq!(
            declared["result"]["capabilities"]["executeCommandProvider"]["commands"],
            json!(["decompile", COMMAND])
        );

        let mut without_provider = capabilities(json!({}));
        assert!(declare_command(&mut without_provider));
        assert_eq!(
            without_provider["result"]["capabilities"]["executeCommandProvider"]["commands"],
            json!([COMMAND])
        );
        assert!(!declare_command(&mut result(0, Value::Null)));
    }
}
