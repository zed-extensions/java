//! Go to test and back.
//!
//! The server finds the tests of a class, and the class a test tests, with
//! `intellij/relatedTests`, which JetBrains' VS Code extension calls for
//! "Go to Test". It answers for the outermost class at any position of a file.
//!
//! Zed has no command for this, so the proxy offers each target as a code
//! action. When the editor asks for code actions, the proxy asks the server for
//! the targets as well, and adds them to the server's own answer, which waits
//! for them, but not for long. Choosing one runs a command only the proxy
//! knows, which asks the editor to open the target (`window/showDocument`). Zed
//! runs a command only when the server declared it, so the proxy adds its
//! command to the `initialize` result. An editor that cannot open a document
//! for a server gets none of this.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use proxy_common::{
    contains_subslice, encode_lsp, file_uri_to_path, parse_lsp_content, raw_has_id, FrameWriter,
    PendingResponses,
};
use serde_json::{json, Value};
use tokio::{sync::watch, task::JoinHandle};

/// The command of the proxy's code actions. The server does not know it.
const COMMAND: &str = "zed.intellij.openRelatedTest";
const RELATED_TESTS: &str = "intellij/relatedTests";
const CODE_ACTION: &str = "textDocument/codeAction";
const EXECUTE_COMMAND: &str = "workspace/executeCommand";
/// The server's code actions do not wait longer than this for the targets.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(1);

pub struct RelatedTests {
    server: FrameWriter,
    editor: FrameWriter,
    pending: Arc<PendingResponses>,
    id_prefix: String,
    next_id: AtomicU64,
    /// Whether the editor opens a document when a server asks for it.
    editor_shows_documents: AtomicBool,
    /// What the server's answers get added, by the id of the editor's request.
    additions: Mutex<HashMap<Value, Addition>>,
    /// Whether the server is gone, so nothing waits for its answers any more.
    server_gone: watch::Sender<bool>,
}

/// A message of the server on its way to the editor.
pub enum ForEditor {
    Now(Vec<u8>),
    Held(HeldActions),
}

/// The server's code actions, which wait for those of the proxy.
pub struct HeldActions {
    raw: Vec<u8>,
    answer: Value,
    lookup: JoinHandle<Vec<Value>>,
    server_gone: watch::Receiver<bool>,
}

impl HeldActions {
    /// The answer for the editor: with the proxy's actions, or as the server
    /// sent it when there are none or the server is gone.
    pub async fn complete(mut self) -> Vec<u8> {
        let actions = tokio::select! {
            actions = self.lookup => actions.unwrap_or_default(),
            _ = self.server_gone.wait_for(|is_gone| *is_gone) => Vec::new(),
        };
        if actions.is_empty() {
            return self.raw;
        }
        add_actions(&mut self.answer, actions);
        encode_lsp(&self.answer).into_bytes()
    }
}

/// What the proxy adds to an answer of the server.
enum Addition {
    /// Its command, to the `initialize` result.
    Command,
    /// The code actions for the targets, once the server has named them.
    Actions(JoinHandle<Vec<Value>>),
}

impl RelatedTests {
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
            id_prefix: format!("{owned_id_prefix}tests-"),
            next_id: AtomicU64::new(1),
            editor_shows_documents: AtomicBool::new(false),
            additions: Mutex::default(),
            server_gone: watch::channel(false).0,
        })
    }

    /// Editor → server: look at `raw`; returns whether it is for the proxy, so
    /// the server must not get it.
    pub fn intercept(self: &Arc<Self>, raw: &[u8]) -> bool {
        let may_concern = contains_subslice(raw, b"\"initialize\"")
            || contains_subslice(raw, CODE_ACTION.as_bytes())
            || contains_subslice(raw, COMMAND.as_bytes())
            || contains_subslice(raw, self.id_prefix.as_bytes());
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
            Some("initialize") if shows_documents(params) => {
                self.editor_shows_documents.store(true, Ordering::Relaxed);
                self.add_to_answer(id, Addition::Command);
            }
            Some(CODE_ACTION) if self.offers_for(params) => {
                let position = json!({
                    "textDocument": params["textDocument"],
                    "position": params["range"]["start"],
                });
                let lookup = tokio::spawn(self.clone().actions(position));
                self.add_to_answer(id, Addition::Actions(lookup));
            }
            Some(EXECUTE_COMMAND) if params["command"] == COMMAND => {
                tokio::spawn(self.clone().open(id, params["arguments"][0].clone()));
                return true;
            }
            None => return self.owns(&id),
            _ => {}
        }
        false
    }

    /// Whether a `textDocument/codeAction` request gets the targets: not when
    /// it asks for some kinds only (`context.only`, as on save), because the
    /// proxy's actions have no kind.
    fn offers_for(&self, params: &Value) -> bool {
        self.editor_shows_documents.load(Ordering::Relaxed)
            && params.pointer("/context/only").is_none()
    }

    fn add_to_answer(&self, id: Value, addition: Addition) {
        self.additions.lock().unwrap().insert(id, addition);
    }

    /// Whether `id` is of a request the proxy sent to the editor, whose answer
    /// is not for the server.
    fn owns(&self, id: &Value) -> bool {
        id.as_str()
            .is_some_and(|id| id.starts_with(&self.id_prefix))
    }

    /// Server → editor: `raw` as the editor gets it, now or once the server
    /// has named the targets.
    pub fn for_editor(&self, raw: Vec<u8>) -> ForEditor {
        if self.additions.lock().unwrap().is_empty() || !raw_has_id(&raw) {
            return ForEditor::Now(raw);
        }
        let Some(mut answer) = parse_lsp_content(&raw).filter(|m| m.get("method").is_none()) else {
            return ForEditor::Now(raw);
        };
        let awaited = answer
            .get("id")
            .and_then(|id| self.additions.lock().unwrap().remove(id));
        match awaited {
            Some(Addition::Command) if declare_command(&mut answer) => {
                ForEditor::Now(encode_lsp(&answer).into_bytes())
            }
            Some(Addition::Actions(lookup)) if is_code_action_result(&answer) => {
                ForEditor::Held(HeldActions {
                    raw,
                    answer,
                    lookup,
                    server_gone: self.server_gone.subscribe(),
                })
            }
            _ => ForEditor::Now(raw),
        }
    }

    /// The server's output has ended: release the answers that wait for it.
    pub fn server_is_gone(&self) {
        self.server_gone.send_replace(true);
    }

    /// The code actions for the targets at the `position` of a file. None
    /// when the server does not answer in time.
    async fn actions(self: Arc<Self>, position: Value) -> Vec<Value> {
        let id = self.next_id();
        let answer = self
            .pending
            .request(&self.server, id, RELATED_TESTS, position, LOOKUP_TIMEOUT)
            .await
            .unwrap_or_default();
        actions_for(&answer["result"])
    }

    /// Answer the editor's command, and ask the editor to open `target`.
    async fn open(self: Arc<Self>, editor_id: Value, target: Value) {
        let answer = json!({ "jsonrpc": "2.0", "id": editor_id, "result": null });
        let _ = self.editor.send_value(&answer).await;
        let Some(params) = show_document(&target) else {
            return;
        };
        let request = json!({
            "jsonrpc": "2.0",
            "id": self.next_id(),
            "method": "window/showDocument",
            "params": params,
        });
        let _ = self.editor.send_value(&request).await;
    }

    fn next_id(&self) -> Value {
        let sequence = self.next_id.fetch_add(1, Ordering::Relaxed);
        format!("{}{sequence}", self.id_prefix).into()
    }
}

/// Whether the editor says in `initialize` that it opens a document when a
/// server asks for it.
fn shows_documents(params: &Value) -> bool {
    params.pointer("/capabilities/window/showDocument/support") == Some(&Value::Bool(true))
}

/// Whether `answer` holds code actions, or none, and not an error.
fn is_code_action_result(answer: &Value) -> bool {
    matches!(answer.get("result"), Some(Value::Array(_) | Value::Null))
}

fn add_actions(answer: &mut Value, actions: Vec<Value>) {
    match answer.get_mut("result") {
        Some(Value::Array(existing)) => existing.extend(actions),
        Some(result) => *result = Value::Array(actions),
        None => {}
    }
}

/// One code action per target of the server's answer to
/// `intellij/relatedTests` that is a file.
fn actions_for(related: &Value) -> Vec<Value> {
    let is_test = related["isTest"].as_bool().unwrap_or(false);
    related["targets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|target| action(target, is_test))
        .collect()
}

fn action(target: &Value, is_test: bool) -> Option<Value> {
    let path = file_uri_to_path(target["uri"].as_str()?)?;
    let name = path.file_stem()?.to_str()?;
    let title = if is_test {
        format!("Go to tested class {name}")
    } else {
        format!("Go to test {name}")
    };
    Some(json!({
        "title": title,
        "command": { "title": title, "command": COMMAND, "arguments": [target] }
    }))
}

/// The `window/showDocument` parameters that open `target`, which must be a
/// file, as only files are offered.
fn show_document(target: &Value) -> Option<Value> {
    let uri = target["uri"].as_str()?;
    file_uri_to_path(uri)?;
    let mut params = json!({ "uri": uri, "takeFocus": true });
    if target["range"].is_object() {
        params["selection"] = target["range"].clone();
    }
    Some(params)
}

/// Add the proxy's command to those of an `initialize` result; returns
/// whether `answer` is such a result.
fn declare_command(answer: &mut Value) -> bool {
    let capabilities = answer
        .pointer_mut("/result/capabilities")
        .and_then(Value::as_object_mut);
    let Some(capabilities) = capabilities else {
        return false;
    };
    let provider = capabilities
        .entry("executeCommandProvider")
        .or_insert_with(|| json!({}));
    let Some(provider) = provider.as_object_mut() else {
        return false;
    };
    let commands = provider.entry("commands").or_insert_with(|| json!([]));
    let Some(commands) = commands.as_array_mut() else {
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

    const CLASS: &str = "file:///project/src/main/java/demo/Greeter.java";
    const TEST: &str = "file:///project/src/test/java/demo/GreeterTest.java";

    struct Session {
        tests: Arc<RelatedTests>,
        pending: Arc<PendingResponses>,
        server: AsyncLspReader<DuplexStream>,
        editor: AsyncLspReader<DuplexStream>,
    }

    impl Session {
        /// A session with an editor that opens documents.
        fn start() -> Self {
            let session = Self::start_without_initialize();
            let editor = json!({ "window": { "showDocument": { "support": true } } });
            let initialize = request(0, "initialize", json!({ "capabilities": editor }));
            assert!(!session.intercepts(initialize));
            session.now(&result(0, json!({ "capabilities": {} })));
            session
        }

        fn start_without_initialize() -> Self {
            let (to_server, server) = duplex(1 << 16);
            let (to_editor, editor) = duplex(1 << 16);
            let pending = Arc::new(PendingResponses::new());
            let tests = RelatedTests::new(
                FrameWriter::start(to_server).0,
                FrameWriter::start(to_editor).0,
                pending.clone(),
                "7-proxy-",
            );
            Self {
                tests,
                pending,
                server: AsyncLspReader::new(server),
                editor: AsyncLspReader::new(editor),
            }
        }

        /// Whether the editor's `message` is for the proxy.
        fn intercepts(&self, message: Value) -> bool {
            self.tests.intercept(encode_lsp(&message).as_bytes())
        }

        /// The server's `message` as the editor gets it, which is at once.
        fn now(&self, message: &Value) -> Value {
            match self.tests.for_editor(encode_lsp(message).into_bytes()) {
                ForEditor::Now(raw) => parse_lsp_content(&raw).unwrap(),
                ForEditor::Held(_) => panic!("the answer is held"),
            }
        }

        /// The server's code actions `message`, which the proxy holds.
        fn held(&self, message: &Value) -> HeldActions {
            match self.tests.for_editor(encode_lsp(message).into_bytes()) {
                ForEditor::Held(held) => held,
                ForEditor::Now(_) => panic!("the answer is not held"),
            }
        }

        /// The held code actions `message` as the editor gets them in the end.
        async fn completed(&self, message: &Value) -> Value {
            let raw = timeout(Duration::from_secs(5), self.held(message).complete())
                .await
                .expect("not completed within five seconds");
            parse_lsp_content(&raw).unwrap()
        }

        /// Ask for code actions as the editor; returns the proxy's lookup.
        async fn ask(&mut self, id: u64, uri: &str) -> Value {
            assert!(!self.intercepts(code_action(id, uri, json!({}))));
            next(&mut self.server).await
        }

        /// Answer the proxy's `lookup` as the server.
        fn answer(&self, lookup: &Value, mut answer: Value) {
            answer["id"] = lookup["id"].clone();
            assert!(self.pending.route(&answer));
        }

        /// The titles of the code actions the editor gets for the server's
        /// `actions`.
        async fn titles(&self, id: u64, actions: Value) -> Vec<String> {
            let answer = self.completed(&result(id, actions)).await;
            let actions = answer["result"].as_array().unwrap();
            actions
                .iter()
                .map(|action| action["title"].as_str().unwrap().to_owned())
                .collect()
        }
    }

    fn request(id: u64, method: &str, params: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    fn result(id: u64, result: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "result": result })
    }

    fn code_action(id: u64, uri: &str, context: Value) -> Value {
        let position = json!({ "line": 14, "character": 20 });
        request(
            id,
            CODE_ACTION,
            json!({
                "textDocument": { "uri": uri },
                "range": { "start": position, "end": position },
                "context": context,
            }),
        )
    }

    fn target(uri: &str) -> Value {
        let range = json!({
            "start": { "line": 9, "character": 6 },
            "end": { "line": 9, "character": 17 }
        });
        json!({ "uri": uri, "range": range })
    }

    fn related(is_test: bool, targets: Value) -> Value {
        json!({ "result": { "isTest": is_test, "targets": targets, "sourceName": "Greeter" } })
    }

    async fn next(reader: &mut AsyncLspReader<DuplexStream>) -> Value {
        let raw = timeout(Duration::from_secs(5), reader.read_message())
            .await
            .expect("no message within five seconds");
        parse_lsp_content(&raw.unwrap().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn a_class_gets_its_tests_after_the_servers_actions() {
        let mut session = Session::start();
        let lookup = session.ask(1, CLASS).await;
        assert_eq!(lookup["method"], RELATED_TESTS);
        assert_eq!(
            lookup["params"],
            json!({
                "textDocument": { "uri": CLASS },
                "position": { "line": 14, "character": 20 }
            })
        );

        session.answer(&lookup, related(false, json!([target(TEST)])));
        let own = json!([{ "title": "Organize imports" }]);
        assert_eq!(
            session.titles(1, own).await,
            ["Organize imports", "Go to test GreeterTest"]
        );
    }

    #[tokio::test]
    async fn a_test_gets_the_classes_it_tests_when_they_are_files() {
        let mut session = Session::start();
        let lookup = session.ask(1, TEST).await;
        let held = session.held(&result(1, Value::Null));

        let other = "file:///project/src/main/java/demo/Other%20Greeter.java";
        let in_jar = "jar:file:///repo/demo.jar!/demo/Greeter.class";
        let targets = json!([target(CLASS), target(other), target(in_jar), {}]);
        session.answer(&lookup, related(true, targets));
        let answer = parse_lsp_content(&held.complete().await).unwrap();
        let go_to = |name: &str| {
            let title = format!("Go to tested class {name}");
            json!({ "title": title, "command": COMMAND })
        };
        let mut expected = [go_to("Greeter"), go_to("Other Greeter")];
        expected[0]["arguments"] = json!([target(CLASS)]);
        expected[1]["arguments"] = json!([target(other)]);
        let commands: Vec<&Value> = answer["result"]
            .as_array()
            .unwrap()
            .iter()
            .map(|action| &action["command"])
            .collect();
        assert_eq!(commands, [&expected[0], &expected[1]]);
    }

    #[tokio::test]
    async fn without_targets_the_servers_answer_stays_as_it_is() {
        let mut session = Session::start();
        let own = json!([{ "title": "Organize imports" }]);
        for (id, answer) in [
            (1, related(false, json!([]))),
            (2, json!({ "result": null })),
            (
                3,
                json!({ "error": { "code": -32601, "message": "Method not found" } }),
            ),
        ] {
            let lookup = session.ask(id, CLASS).await;
            session.answer(&lookup, answer);
            let actions = result(id, own.clone());
            assert_eq!(session.completed(&actions).await, actions);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_servers_actions_do_not_wait_for_a_slow_lookup() {
        let mut session = Session::start();
        let lookup = session.ask(1, CLASS).await;
        let actions = result(1, json!([{ "title": "Organize imports" }]));
        let held = session.held(&actions);

        let asked = tokio::time::Instant::now();
        assert_eq!(parse_lsp_content(&held.complete().await), Some(actions));
        assert_eq!(asked.elapsed(), LOOKUP_TIMEOUT);
        assert_eq!(next(&mut session.server).await["method"], "$/cancelRequest");
        session.answer(&lookup, related(false, json!([target(TEST)])));
        assert!(session.tests.additions.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn held_actions_are_released_when_the_server_is_gone() {
        let mut session = Session::start();
        session.ask(1, CLASS).await;
        let actions = result(1, json!([{ "title": "Organize imports" }]));
        let held = session.held(&actions);

        session.tests.server_is_gone();
        let released = timeout(LOOKUP_TIMEOUT / 2, held.complete()).await;
        assert_eq!(parse_lsp_content(&released.unwrap()), Some(actions));
    }

    #[tokio::test]
    async fn other_requests_and_answers_are_left_alone() {
        let mut session = Session::start();
        let only = json!({ "only": ["source.organizeImports"] });
        assert!(!session.intercepts(code_action(1, CLASS, only)));
        assert_eq!(session.now(&result(1, json!([]))), result(1, json!([])));

        session.ask(2, CLASS).await;
        let from_server = request(2, "workspace/configuration", json!({}));
        assert_eq!(session.now(&from_server), from_server);
        let error = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "error": { "code": -32800, "message": "cancelled" }
        });
        assert_eq!(session.now(&error), error);
        assert!(session.tests.additions.lock().unwrap().is_empty());

        let other_command = json!({ "command": "applyModCommand" });
        assert!(!session.intercepts(request(3, EXECUTE_COMMAND, other_command)));
    }

    #[tokio::test]
    async fn the_command_asks_the_editor_to_open_the_target() {
        let mut session = Session::start();
        let run = json!({ "command": COMMAND, "arguments": [target(TEST)] });
        assert!(session.intercepts(request(4, EXECUTE_COMMAND, run)));
        assert_eq!(next(&mut session.editor).await, result(4, Value::Null));

        let show = next(&mut session.editor).await;
        assert_eq!(show["method"], "window/showDocument");
        assert_eq!(
            show["params"],
            json!({ "uri": TEST, "takeFocus": true, "selection": target(TEST)["range"] })
        );
        let shown = json!({ "jsonrpc": "2.0", "id": show["id"], "result": { "success": true } });
        assert!(session.intercepts(shown));
    }

    #[tokio::test]
    async fn only_a_file_is_opened() {
        let mut session = Session::start();
        for (id, argument) in [(5, json!({ "uri": "https://example.com/" })), (6, json!(7))] {
            let run = json!({ "command": COMMAND, "arguments": [argument] });
            assert!(session.intercepts(request(id, EXECUTE_COMMAND, run)));
            assert_eq!(next(&mut session.editor).await, result(id, Value::Null));
        }
        let run = json!({ "command": COMMAND, "arguments": [{ "uri": CLASS }] });
        assert!(session.intercepts(request(7, EXECUTE_COMMAND, run)));
        assert_eq!(next(&mut session.editor).await, result(7, Value::Null));
        let show = next(&mut session.editor).await;
        assert_eq!(show["params"], json!({ "uri": CLASS, "takeFocus": true }));
    }

    #[tokio::test]
    async fn the_command_is_declared_in_the_initialize_result() {
        let editor = json!({ "window": { "showDocument": { "support": true } } });
        for (own, declared) in [
            (
                json!({ "executeCommandProvider": { "commands": ["decompile"] } }),
                json!(["decompile", COMMAND]),
            ),
            (json!({}), json!([COMMAND])),
        ] {
            let session = Session::start_without_initialize();
            let initialize = request(0, "initialize", json!({ "capabilities": editor }));
            assert!(!session.intercepts(initialize));
            let answer = session.now(&result(0, json!({ "capabilities": own })));
            assert_eq!(
                answer["result"]["capabilities"]["executeCommandProvider"]["commands"],
                declared
            );
        }
    }

    #[tokio::test]
    async fn an_editor_that_opens_no_documents_gets_nothing() {
        let session = Session::start_without_initialize();
        assert!(!session.intercepts(request(0, "initialize", json!({ "capabilities": {} }))));
        let initialized = result(0, json!({ "capabilities": {} }));
        assert_eq!(session.now(&initialized), initialized);

        assert!(!session.intercepts(code_action(1, CLASS, json!({}))));
        assert_eq!(session.now(&result(1, json!([]))), result(1, json!([])));
        assert!(session.tests.additions.lock().unwrap().is_empty());
    }
}
