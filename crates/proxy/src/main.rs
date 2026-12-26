mod completions;
mod decompile;
use java_proxy::{http::Channel, lsp_warn, navigation_cache, Backend, Routers};
use proxy_common::contract::{JavaServer, ProxyRequest, DECOMPILED_DIR, LIBRARY_SOURCES_DIR};
mod test_runner;

use completions::{process_completions, sanitize_resolved_completion};
use decompile::{DecompileCoordinator, Priority, RewriteJob, RewriteMode};
#[cfg(test)]
use proxy_common::contract::sha1_hex as hex_encode;
use proxy_common::{
    contains_subslice, encode_lsp, file_uri_to_path, parse_lsp_content, raw_has_id, AsyncLspReader,
    FrameWriter, PendingResponses,
};
use serde_json::{json, Value};
#[cfg(test)]
use std::fs;
use std::{
    collections::{HashMap, HashSet},
    io,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RewriteKind {
    Locations,
    Documentation,
    Completion,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TrackedRequest {
    token: u64,
    method: String,
    rewrite: RewriteKind,
    original_params: Option<Value>,
}

impl TrackedRequest {
    fn new(token: u64, method: &str, rewrite: RewriteKind, original_params: Option<Value>) -> Self {
        Self {
            token,
            method: method.to_string(),
            rewrite,
            original_params,
        }
    }
}

/// Request retirement and receipt of a server reply must agree on who answers the editor.
#[derive(Default)]
struct Requests {
    tracked: HashMap<Value, TrackedRequest>,
    active: HashMap<Value, u64>,
    suppressed: HashSet<Value>,
    latest_workspace: Option<(Value, u64)>,
}

impl Requests {
    fn clear_latest(&mut self, token: u64) {
        if self
            .latest_workspace
            .as_ref()
            .is_some_and(|(_, latest)| *latest == token)
        {
            self.latest_workspace = None;
        }
    }

    fn finish_rewrite(&mut self, id: &Value, token: u64) -> bool {
        if self.active.get(id) != Some(&token) {
            return false;
        }
        self.active.remove(id);
        self.clear_latest(token);
        true
    }
}

type SharedRequests = Arc<Mutex<Requests>>;

use tokio::io::AsyncRead;

struct StdinContext {
    writer: FrameWriter,
    requests: SharedRequests,
    jobs: Arc<AtomicU64>,
    decompile: DecompileCoordinator,
    output: FrameWriter,
}

struct StdoutContext {
    pending: Arc<PendingResponses>,
    requests: SharedRequests,
    decompile: DecompileCoordinator,
    output: FrameWriter,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputRoute {
    Forward,
    Consumed,
}

#[derive(Debug, PartialEq)]
enum OutputRoute {
    Raw(Vec<u8>),
    Value(Value),
    Consumed,
}

fn main() {
    java_proxy::run::<Jdtls>();
}
struct Jdtls;
impl Backend for Jdtls {
    const SERVER: JavaServer = JavaServer::Jdtls;
    fn start(
        writer: FrameWriter,
        reader: tokio::process::ChildStdout,
        output: FrameWriter,
        pending: Arc<PendingResponses>,
        prefix: String,
    ) -> Routers {
        let decompile =
            DecompileCoordinator::new(writer.clone(), Arc::clone(&pending), prefix.clone());

        let job_counter = Arc::new(AtomicU64::new(1));

        // Track requests whose responses may contain jdt:// URIs so they can be
        // intercepted and rewritten.
        let requests = SharedRequests::default();

        let stdin_context = StdinContext {
            writer: writer.clone(),
            requests: Arc::clone(&requests),
            jobs: Arc::clone(&job_counter),
            decompile: decompile.clone(),
            output: output.clone(),
        };

        let stdout_context = StdoutContext {
            pending: Arc::clone(&pending),
            requests: Arc::clone(&requests),
            decompile: decompile.clone(),
            output: output.clone(),
        };
        Routers {
            input: Box::pin(run_zed_input(stdin_context)),
            output: tokio::spawn(run_jdtls_output(reader, stdout_context)),
            shutdown: Box::pin(async move {
                decompile.shutdown().await;
                decompile.cleanup_cache();
            }),
        }
    }
    async fn request(channel: Channel, request: ProxyRequest) -> Value {
        if request.method != "zed/javaTestRunner/start" {
            return channel.request(request).await;
        }
        let adapter_port = request.params["adapterPort"]
            .as_u64()
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port > 0);
        let result = match adapter_port {
            Some(port) => crate::test_runner::start(port).await,
            None => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid DAP port",
            )),
        };
        match result {
            Ok((dap_port, result_port)) => serde_json::json!({
                "result": { "dapPort": dap_port, "resultPort": result_port }
            }),
            Err(error) => serde_json::json!({
                "error": { "code": -32603, "message": error.to_string() }
            }),
        }
    }
}

async fn run_zed_input(context: StdinContext) {
    let mut reader = AsyncLspReader::new(tokio::io::stdin());
    while let Ok(Some(raw)) = reader.read_message().await {
        let raw = if raw_has_id(&raw) && contains_subslice(&raw, DECOMPILED_DIR.as_bytes()) {
            tokio::task::spawn_blocking(move || rewrite_request_uri(raw))
                .await
                .unwrap()
        } else {
            raw
        };
        if route_zed_message(&context, &raw).await == InputRoute::Forward
            && context.writer.write(raw).await.is_err()
        {
            break;
        }
    }
}

async fn route_zed_message(context: &StdinContext, raw: &[u8]) -> InputRoute {
    if !raw_has_id(raw)
        && !contains_subslice(raw, b"$/cancelRequest")
        && !contains_subslice(raw, DECOMPILED_DIR.as_bytes())
        && !contains_subslice(raw, LIBRARY_SOURCES_DIR.as_bytes())
    {
        return InputRoute::Forward;
    }
    let Some(message) = parse_lsp_content(raw) else {
        return InputRoute::Forward;
    };
    if contains_subslice(raw, LIBRARY_SOURCES_DIR.as_bytes()) {
        if let Some(route) = navigation_cache::route_foreign(&message, LIBRARY_SOURCES_DIR) {
            if let navigation_cache::Foreign::Respond(response) = route {
                let _ = context.output.send_value(&response).await;
            }
            return InputRoute::Consumed;
        }
    }
    if message.get("method").and_then(Value::as_str) == Some("$/cancelRequest") {
        return route_zed_cancellation(context, &message).await;
    }
    // An ID in a notification payload must not turn it into an editor request.
    if message.get("id").is_some() {
        track_zed_request(context, &message).await;
    } else if is_decompiled_document_notification(&message) {
        return InputRoute::Consumed;
    }
    InputRoute::Forward
}

/// Rewrite `file://` document URIs that point at a cached decompiled source
/// file back to their original `jdt://` URI before forwarding to JDTLS. This is
/// what makes further navigation *inside* a decompiled class work.
fn rewrite_request_uri(raw: Vec<u8>) -> Vec<u8> {
    if !contains_subslice(&raw, DECOMPILED_DIR.as_bytes()) {
        return raw;
    }
    let Some(mut message) = parse_lsp_content(&raw) else {
        return raw;
    };
    if message.get("id").is_none() {
        return raw;
    }
    let Some(file_uri) = message
        .pointer("/params/textDocument/uri")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return raw;
    };
    let Some(path) = file_uri_to_path(&file_uri) else {
        return raw;
    };
    let Some(jdt_uri) = decompile::jdt_uri_for_cached_file(&path) else {
        return raw;
    };

    *message.pointer_mut("/params/textDocument/uri").unwrap() = Value::String(jdt_uri);
    encode_lsp(&message).into_bytes()
}

/// Whether an editor notification concerns a decompiled-source document whose
/// lifecycle JDTLS must not observe.
fn is_decompiled_document_notification(message: &Value) -> bool {
    navigation_cache::is_lifecycle_notification_in(message, DECOMPILED_DIR)
}

async fn route_zed_cancellation(context: &StdinContext, message: &Value) -> InputRoute {
    let Some(id) = message.pointer("/params/id") else {
        return InputRoute::Forward;
    };
    {
        let mut requests = context.requests.lock().unwrap();
        if requests.suppressed.contains(id) {
            return InputRoute::Consumed;
        }
        if let Some(request) = requests.tracked.remove(id) {
            requests.clear_latest(request.token);
            return InputRoute::Forward;
        }
        let Some(token) = requests.active.remove(id) else {
            return InputRoute::Forward;
        };
        requests.clear_latest(token);
        context.decompile.cancel(token);
    }
    let _ = context.output.send_value(&request_canceled(id)).await;
    InputRoute::Consumed
}

async fn track_zed_request(context: &StdinContext, message: &Value) {
    let token = context.jobs.fetch_add(1, Ordering::Relaxed);
    let Some((id, request)) = tracked_request_for(message, token) else {
        return;
    };
    let retired = {
        let mut requests = context.requests.lock().unwrap();
        let retired = if request.method == "workspace/symbol" {
            let previous = requests.latest_workspace.replace((id.clone(), token));
            previous.and_then(|(id, previous_token)| {
                if requests
                    .tracked
                    .get(&id)
                    .is_some_and(|r| r.token == previous_token)
                {
                    requests.tracked.remove(&id);
                    requests.suppressed.insert(id.clone());
                    context.writer.cancel(&id);
                } else if requests.finish_rewrite(&id, previous_token) {
                    context.decompile.cancel(previous_token);
                } else {
                    return None;
                }
                Some(id)
            })
        } else {
            None
        };
        if let Some(previous) = requests.tracked.insert(id.clone(), request) {
            requests.clear_latest(previous.token);
        }
        if let Some(active) = requests.active.remove(&id) {
            requests.clear_latest(active);
            context.decompile.cancel(active);
        }
        retired
    };
    if let Some(id) = retired {
        let _ = context.output.send_value(&request_canceled(&id)).await;
    }
}

async fn run_jdtls_output(reader: impl AsyncRead + Unpin, context: StdoutContext) {
    let mut reader = AsyncLspReader::new(reader);
    while let Ok(Some(raw)) = reader.read_message().await {
        let frame = match route_jdtls_message(&context, raw).await {
            OutputRoute::Raw(raw) => raw,
            OutputRoute::Value(message) => encode_lsp(&message).into_bytes(),
            OutputRoute::Consumed => continue,
        };
        if context.output.send_raw(frame).await.is_err() {
            break;
        }
    }
}

async fn route_jdtls_message(context: &StdoutContext, raw: Vec<u8>) -> OutputRoute {
    // A reply can only need routing after its request has been registered.
    let has_editor_requests = {
        let requests = context.requests.lock().unwrap();
        !requests.tracked.is_empty() || !requests.suppressed.is_empty()
    };
    if (!has_editor_requests && !context.pending.has_owned_ids()) || !raw_has_id(&raw) {
        return OutputRoute::Raw(raw);
    }
    let Some(message) = parse_lsp_content(&raw) else {
        return OutputRoute::Raw(raw);
    };
    if message.get("method").is_some() {
        return OutputRoute::Raw(raw);
    }
    if context.pending.route(&message) {
        return OutputRoute::Consumed;
    }
    let Some(id) = message.get("id").cloned() else {
        return OutputRoute::Raw(raw);
    };
    let (request, rewrite) = {
        let mut requests = context.requests.lock().unwrap();
        if requests.suppressed.remove(&id) {
            return OutputRoute::Consumed;
        }
        let Some(request) = requests.tracked.remove(&id) else {
            return OutputRoute::Raw(raw);
        };
        // Escaped JSON can spell part of the jdt: scheme with Unicode escapes.
        let rewrite = message.get("error").is_none()
            && request.rewrite != RewriteKind::Completion
            && (contains_subslice(&raw, b"jdt:") || contains_subslice(&raw, br"\u"));
        if rewrite {
            requests.active.insert(id.clone(), request.token);
        } else {
            requests.clear_latest(request.token);
        }
        (request, rewrite)
    };
    if rewrite {
        return queue_rewrite_response(context, message, id, request).await;
    }

    let mut message = message;
    if let Some(fallback) = completion_resolve_fallback(&message, &request) {
        if should_log_completion_fallback() {
            lsp_warn!(
                "JDTLS completion resolution failed with -32603; \
                 using the unresolved item, so documentation, imports, \
                 commands, or additional edits may be missing"
            );
        }
        return OutputRoute::Value(fallback);
    }
    if message.get("error").is_some() {
        return OutputRoute::Raw(raw);
    }
    if request.rewrite == RewriteKind::Completion {
        return if process_completions(&mut message) {
            OutputRoute::Value(message)
        } else {
            OutputRoute::Raw(raw)
        };
    }
    if request.method == "completionItem/resolve" && sanitize_resolved_completion(&mut message) {
        OutputRoute::Value(message)
    } else {
        OutputRoute::Raw(raw)
    }
}

async fn queue_rewrite_response(
    context: &StdoutContext,
    message: Value,
    id: Value,
    request: TrackedRequest,
) -> OutputRoute {
    let sanitize_completion = request.method == "completionItem/resolve";
    let mode = match request.rewrite {
        RewriteKind::Locations => RewriteMode::Locations,
        RewriteKind::Documentation => RewriteMode::Strings,
        RewriteKind::Completion => unreachable!(),
    };
    let priority = if request.method == "workspace/symbol" {
        Priority::Bulk
    } else {
        Priority::Interactive
    };
    let deadline = tokio::time::Instant::now() + rewrite_timeout(&request.method);
    if context.decompile.consume_cancellation(request.token) {
        return OutputRoute::Consumed;
    }

    let token = request.token;
    let output = context.output.clone();
    let requests = Arc::clone(&context.requests);
    let completion_coordinator = context.decompile.clone();
    let job = RewriteJob {
        token,
        message,
        mode,
        priority,
        deadline,
        complete: Box::new(move |mut message| {
            Box::pin(async move {
                if sanitize_completion {
                    sanitize_resolved_completion(&mut message);
                }
                let owns_response = requests.lock().unwrap().finish_rewrite(&id, token);
                completion_coordinator.consume_cancellation(token);
                if owns_response {
                    let _ = output.send_value(&message).await;
                }
            })
        }),
    };
    if let Err(job) = context.decompile.submit(job) {
        let RewriteJob {
            message, complete, ..
        } = job;
        complete(message).await;
    }
    OutputRoute::Consumed
}

// --- Utilities ---

fn request_canceled(id: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32800,
            "message": "Request cancelled."
        }
    })
}

fn should_log_completion_fallback() -> bool {
    static LAST_WARNING: OnceLock<Mutex<Option<std::time::Instant>>> = OnceLock::new();
    let now = std::time::Instant::now();
    let mut last = LAST_WARNING
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap();
    if last
        .is_some_and(|previous| now.duration_since(previous) < std::time::Duration::from_secs(60))
    {
        return false;
    }
    *last = Some(now);
    true
}

fn tracked_request_for(msg: &Value, token: u64) -> Option<(Value, TrackedRequest)> {
    let method = msg.get("method")?.as_str()?;
    let id = msg.get("id")?.clone();
    let rewrite = match method {
        "textDocument/completion" => RewriteKind::Completion,
        "textDocument/definition"
        | "textDocument/declaration"
        | "textDocument/typeDefinition"
        | "textDocument/implementation"
        | "textDocument/references"
        | "textDocument/prepareCallHierarchy"
        | "callHierarchy/incomingCalls"
        | "callHierarchy/outgoingCalls"
        | "textDocument/prepareTypeHierarchy"
        | "typeHierarchy/supertypes"
        | "typeHierarchy/subtypes"
        | "workspace/symbol" => RewriteKind::Locations,
        "textDocument/hover" | "textDocument/signatureHelp" | "completionItem/resolve" => {
            RewriteKind::Documentation
        }
        _ => return None,
    };

    let original_params = if method == "completionItem/resolve" {
        msg.get("params")
            .filter(|params| params.is_object())
            .cloned()
    } else {
        None
    };

    Some((
        id,
        TrackedRequest::new(token, method, rewrite, original_params),
    ))
}

fn completion_resolve_fallback(message: &Value, request: &TrackedRequest) -> Option<Value> {
    if request.method != "completionItem/resolve"
        || message.pointer("/error/code").and_then(Value::as_i64) != Some(-32603)
    {
        return None;
    }
    let item = request.original_params.as_ref()?;
    Some(json!({
        "jsonrpc": "2.0",
        "id": message.get("id")?.clone(),
        "result": item,
    }))
}

fn rewrite_timeout(method: &str) -> std::time::Duration {
    match method {
        "textDocument/hover" | "textDocument/signatureHelp" | "completionItem/resolve" => {
            std::time::Duration::from_millis(500)
        }
        "workspace/symbol" => std::time::Duration::from_secs(1),
        _ => std::time::Duration::from_secs(2),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct RoutingFixture {
        writer: FrameWriter,
        jobs: Arc<AtomicU64>,
        pending: Arc<PendingResponses>,
        requests: SharedRequests,
        decompile: DecompileCoordinator,
        output: FrameWriter,
    }

    impl RoutingFixture {
        fn new() -> Self {
            let (writer, _) = FrameWriter::start(tokio::io::sink());
            let pending = Arc::new(PendingResponses::new());
            let decompile = DecompileCoordinator::new(
                writer.clone(),
                Arc::clone(&pending),
                "routing-test-".to_string(),
            );
            Self {
                writer,
                jobs: Arc::new(AtomicU64::new(1)),
                pending,
                requests: SharedRequests::default(),
                decompile,
                output: FrameWriter::start(tokio::io::sink()).0,
            }
        }

        fn stdin_context(&self) -> StdinContext {
            StdinContext {
                writer: self.writer.clone(),
                requests: Arc::clone(&self.requests),
                jobs: Arc::clone(&self.jobs),
                decompile: self.decompile.clone(),
                output: self.output.clone(),
            }
        }

        fn stdout_context(&self) -> StdoutContext {
            StdoutContext {
                pending: Arc::clone(&self.pending),
                requests: Arc::clone(&self.requests),
                decompile: self.decompile.clone(),
                output: self.output.clone(),
            }
        }
    }

    fn frame(value: &Value) -> Vec<u8> {
        encode_lsp(value).into_bytes()
    }

    #[tokio::test]
    async fn jdtls_never_sees_intellij_library_sources() {
        let fixture = RoutingFixture::new();
        let context = fixture.stdin_context();
        let uri = proxy_common::test_util::cached_document_uri(LIBRARY_SOURCES_DIR);
        let did_open = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri, "languageId": "java", "version": 1, "text": "" } }
        });
        assert_eq!(
            route_zed_message(&context, &frame(&did_open)).await,
            InputRoute::Consumed
        );

        let hover = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "textDocument/hover",
            "params": { "textDocument": { "uri": uri }, "position": { "line": 0, "character": 0 } }
        });
        assert_eq!(
            route_zed_message(&context, &frame(&hover)).await,
            InputRoute::Consumed
        );
        assert!(fixture.requests.lock().unwrap().tracked.is_empty());
    }

    #[tokio::test]
    async fn stdin_router_tracks_requests_and_forwards_cancellation_before_rewrite() {
        let fixture = RoutingFixture::new();
        let context = fixture.stdin_context();
        let request = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "textDocument/definition",
            "params": {}
        });

        assert_eq!(
            route_zed_message(&context, &frame(&request)).await,
            InputRoute::Forward
        );
        assert_eq!(
            fixture.requests.lock().unwrap().tracked.get(&json!(7)),
            Some(&TrackedRequest::new(
                1,
                "textDocument/definition",
                RewriteKind::Locations,
                None
            ))
        );

        let cancellation = json!({
            "jsonrpc": "2.0",
            "method": "$/cancelRequest",
            "params": { "id": 7 }
        });
        assert_eq!(
            route_zed_message(&context, &frame(&cancellation)).await,
            InputRoute::Forward
        );
        assert!(fixture.requests.lock().unwrap().tracked.is_empty());
    }

    #[test]
    fn rewrites_decompiled_file_request_uri() {
        let dir = std::env::temp_dir().join("jdtls_decompiled/rewrite-test");
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("String.java");
        fs::write(&target, "class String {}").unwrap();
        fs::write(
            format!("{}.jdt-uri", target.display()),
            "jdt://contents/java.base/java.lang/String.class",
        )
        .unwrap();

        let file_uri = proxy_common::path_to_file_uri(&target);
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "textDocument/definition",
            "params": {
                "textDocument": { "uri": file_uri },
                "position": { "line": 0, "character": 0 }
            }
        });

        let notification = frame(&json!({
            "jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": file_uri, "text": "id" } }
        }));
        assert_eq!(rewrite_request_uri(notification.clone()), notification);
        let rewritten = rewrite_request_uri(frame(&request));
        let parsed = parse_lsp_content(&rewritten).unwrap();
        assert_eq!(
            parsed["params"]["textDocument"]["uri"],
            json!("jdt://contents/java.base/java.lang/String.class")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn decompiled_document_notifications_are_recognized() {
        assert!(is_decompiled_document_notification(&json!({
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": proxy_common::test_util::cached_document_uri(DECOMPILED_DIR)
                }
            }
        })));
        assert!(!is_decompiled_document_notification(&json!({
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": "file:///workspace/Foo.java"
                }
            }
        })));
        assert!(!is_decompiled_document_notification(&json!({
            "method": "textDocument/publishDiagnostics",
            "params": {
                "textDocument": {
                    "uri": proxy_common::test_util::cached_document_uri(DECOMPILED_DIR)
                }
            }
        })));
    }

    #[tokio::test]
    async fn suppresses_decompiled_document_notifications() {
        let fixture = RoutingFixture::new();
        let context = fixture.stdin_context();
        let notification = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": proxy_common::test_util::cached_document_uri(DECOMPILED_DIR),
                    "text": "id"
                }
            }
        });

        assert_eq!(
            route_zed_message(&context, &frame(&notification)).await,
            InputRoute::Consumed
        );
    }

    #[tokio::test]
    async fn stdout_router_returns_processed_completion_values() {
        let fixture = RoutingFixture::new();
        let context = fixture.stdout_context();
        fixture.requests.lock().unwrap().tracked.insert(
            json!(9),
            TrackedRequest::new(1, "textDocument/completion", RewriteKind::Completion, None),
        );
        let response = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "result": [{
                "kind": 15,
                "textEditText": "$TM_SELECTED_TEXT.field"
            }]
        });

        assert_eq!(
            route_jdtls_message(&context, frame(&response)).await,
            OutputRoute::Value(json!({
                "jsonrpc": "2.0",
                "id": 9,
                "result": [{
                    "kind": 15,
                    "textEditText": ".field"
                }]
            }))
        );
        assert!(fixture.requests.lock().unwrap().tracked.is_empty());
    }

    #[tokio::test]
    async fn stdout_router_consumes_pending_and_suppressed_responses() {
        let fixture = RoutingFixture::new();
        let context = fixture.stdout_context();
        let pending_id = json!("proxy-request");
        let receiver = fixture.pending.register(pending_id.clone());
        let pending_response = json!({ "jsonrpc": "2.0", "id": pending_id, "result": "ok" });

        assert_eq!(
            route_jdtls_message(&context, frame(&pending_response)).await,
            OutputRoute::Consumed
        );
        assert_eq!(receiver.await.unwrap(), pending_response);

        let suppressed_id = json!("superseded-request");
        fixture
            .requests
            .lock()
            .unwrap()
            .suppressed
            .insert(suppressed_id.clone());
        let server_request =
            frame(&json!({"id": suppressed_id, "method": "workspace/configuration"}));
        assert_eq!(
            route_jdtls_message(&context, server_request.clone()).await,
            OutputRoute::Raw(server_request)
        );
        let suppressed_response = json!({ "jsonrpc": "2.0", "id": suppressed_id, "result": null });
        assert_eq!(
            route_jdtls_message(&context, frame(&suppressed_response)).await,
            OutputRoute::Consumed
        );
        assert!(!fixture
            .requests
            .lock()
            .unwrap()
            .suppressed
            .contains(&json!("superseded-request")));
    }

    #[tokio::test]
    async fn forwards_unmodified_tracked_replies_and_retires_the_request() {
        let fixture = RoutingFixture::new();
        let input = fixture.stdin_context();
        let output = fixture.stdout_context();
        for (method, result) in [
            (
                "workspace/symbol",
                json!([{"location":{"uri":"file:///project/A.java"}}]),
            ),
            ("textDocument/hover", json!({"contents":"documentation"})),
            ("textDocument/completion", json!([{"label":"A","kind":7}])),
            ("completionItem/resolve", json!({"label":"A"})),
        ] {
            track_zed_request(&input, &json!({"id":1, "method":method})).await;
            let raw = frame(&json!({"id":1,"result":result}));
            assert_eq!(
                route_jdtls_message(&output, raw.clone()).await,
                OutputRoute::Raw(raw)
            );
            assert!(fixture.requests.lock().unwrap().tracked.is_empty());
            assert!(output.requests.lock().unwrap().latest_workspace.is_none());
        }
    }

    #[tokio::test]
    async fn escaped_jdt_scheme_still_reaches_the_decompiler() {
        let fixture = RoutingFixture::new();
        let input = fixture.stdin_context();
        let output = fixture.stdout_context();
        track_zed_request(&input, &json!({"id":2,"method":"textDocument/definition"})).await;
        let body = r#"{"id":2,"result":{"uri":"\u006adt:\/\/contents/A.class"}}"#;
        let raw = format!("Content-Length: {}\r\n\r\n{body}", body.len()).into_bytes();
        assert_eq!(
            route_jdtls_message(&output, raw).await,
            OutputRoute::Consumed
        );
        assert!(fixture.requests.lock().unwrap().tracked.is_empty());
        fixture.decompile.shutdown().await;
    }

    #[tokio::test]
    async fn stdio_routers_preserve_unhandled_raw_frames() {
        let fixture = RoutingFixture::new();
        let stdin_context = fixture.stdin_context();
        let stdout_context = fixture.stdout_context();
        let malformed = b"Content-Length: 6\r\n\r\n{\"id\":".to_vec();

        assert_eq!(
            route_zed_message(&stdin_context, &malformed).await,
            InputRoute::Forward
        );
        assert_eq!(
            route_jdtls_message(&stdout_context, malformed.clone()).await,
            OutputRoute::Raw(malformed)
        );
    }

    #[test]
    fn tracks_location_response_methods() {
        let methods = [
            "textDocument/definition",
            "textDocument/declaration",
            "textDocument/typeDefinition",
            "textDocument/implementation",
            "textDocument/references",
            "textDocument/prepareCallHierarchy",
            "callHierarchy/incomingCalls",
            "callHierarchy/outgoingCalls",
            "textDocument/prepareTypeHierarchy",
            "typeHierarchy/supertypes",
            "typeHierarchy/subtypes",
            "workspace/symbol",
        ];

        for method in methods {
            let request = json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": method,
                "params": {}
            });

            assert_eq!(
                tracked_request_for(&request, 42),
                Some((
                    json!(7),
                    TrackedRequest::new(42, method, RewriteKind::Locations, None)
                )),
                "{method} should rewrite location URIs"
            );
        }
    }

    #[test]
    fn tracks_completion_resolve_documentation() {
        let request = json!({
            "jsonrpc": "2.0",
            "id": "resolve-1",
            "method": "completionItem/resolve",
            "params": { "label": "String" }
        });

        assert_eq!(
            tracked_request_for(&request, 43),
            Some((
                json!("resolve-1"),
                TrackedRequest::new(
                    43,
                    "completionItem/resolve",
                    RewriteKind::Documentation,
                    Some(json!({ "label": "String" }))
                )
            ))
        );
    }

    #[test]
    fn ignores_untracked_requests_and_notifications() {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "textDocument/rename",
            "params": {}
        });
        let notification = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {}
        });

        assert_eq!(tracked_request_for(&request, 1), None);
        assert_eq!(tracked_request_for(&notification, 2), None);
    }

    #[test]
    fn tracks_completion_responses_by_method() {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "textDocument/completion",
            "params": {}
        });

        assert_eq!(
            tracked_request_for(&request, 44),
            Some((
                json!(9),
                TrackedRequest::new(44, "textDocument/completion", RewriteKind::Completion, None)
            ))
        );
    }

    #[tokio::test]
    async fn superseded_search_cancels_the_unanswered_request() {
        check_superseded_search(false).await;
    }

    #[tokio::test]
    async fn superseded_search_cancels_the_active_rewrite() {
        check_superseded_search(true).await;
    }

    async fn check_superseded_search(already_rewriting: bool) {
        let mut fixture = RoutingFixture::new();
        let (writer, reader) = tokio::io::duplex(4096);
        fixture.output = FrameWriter::start(writer).0;
        let input = fixture.stdin_context();
        let output = fixture.stdout_context();
        let old = json!(101);
        track_zed_request(&input, &json!({"id":old,"method":"workspace/symbol"})).await;
        if already_rewriting {
            let result = json!([{"name":"A","location":{"uri":"jdt://contents/A.class"}}]);
            assert_eq!(
                route_jdtls_message(&output, frame(&json!({"id":old,"result":result}))).await,
                OutputRoute::Consumed
            );
            let requests = fixture.requests.lock().unwrap();
            assert!(requests.tracked.is_empty());
            assert_eq!(requests.active.get(&old), Some(&1));
        }
        track_zed_request(&input, &json!({"id":102,"method":"workspace/symbol"})).await;
        if already_rewriting {
            assert!(!fixture.requests.lock().unwrap().finish_rewrite(&old, 1));
        } else {
            assert_eq!(
                route_jdtls_message(&output, frame(&json!({"id":old,"result":[]}))).await,
                OutputRoute::Consumed
            );
        }
        let current = frame(&json!({"id":102,"result":[]}));
        assert_eq!(
            route_jdtls_message(&output, current.clone()).await,
            OutputRoute::Raw(current.clone())
        );
        fixture.output.send_raw(current.clone()).await.unwrap();
        let mut editor = AsyncLspReader::new(reader);
        assert_eq!(
            parse_lsp_content(&editor.read_message().await.unwrap().unwrap()),
            Some(request_canceled(&old))
        );
        assert_eq!(editor.read_message().await.unwrap().unwrap(), current);
        fixture.decompile.shutdown().await;
    }

    #[test]
    fn suppressed_response_ids_remain_owned_until_the_response_arrives() {
        let mut suppressed = HashSet::new();
        for id in 0..=1024 {
            suppressed.insert(json!(id));
        }

        assert!(suppressed.contains(&json!(0)));
        assert!(suppressed.remove(&json!(0)));
        assert!(!suppressed.contains(&json!(0)));
        assert!(suppressed.remove(&json!(1024)));
    }

    #[test]
    fn cancellation_response_preserves_request_id() {
        assert_eq!(
            request_canceled(&json!("request-1")),
            json!({
                "jsonrpc": "2.0",
                "id": "request-1",
                "error": {
                    "code": -32800,
                    "message": "Request cancelled."
                }
            })
        );
    }

    #[tokio::test]
    async fn cancellation_removes_unanswered_tracking_state() {
        let fixture = RoutingFixture::new();
        let input = fixture.stdin_context();
        let id = json!("hover-1");
        track_zed_request(&input, &json!({"id":id,"method":"textDocument/hover"})).await;
        assert_eq!(
            route_zed_cancellation(&input, &json!({"params":{"id":id}})).await,
            InputRoute::Forward
        );
        assert!(fixture.requests.lock().unwrap().tracked.is_empty());
        fixture.decompile.shutdown().await;
    }

    #[test]
    fn falls_back_only_for_internal_completion_resolve_errors() {
        let request = TrackedRequest::new(
            1,
            "completionItem/resolve",
            RewriteKind::Documentation,
            Some(json!({ "label": "value", "kind": 6 })),
        );
        let internal = json!({
            "jsonrpc": "2.0",
            "id": 5,
            "error": { "code": -32603, "message": "Invalid completion proposal" }
        });
        let canceled = json!({
            "jsonrpc": "2.0",
            "id": 5,
            "error": { "code": -32800, "message": "Request cancelled" }
        });

        assert_eq!(
            completion_resolve_fallback(&internal, &request),
            Some(json!({
                "jsonrpc": "2.0",
                "id": 5,
                "result": { "label": "value", "kind": 6 }
            }))
        );
        assert_eq!(completion_resolve_fallback(&canceled, &request), None);
    }

    #[test]
    fn malformed_completion_resolve_params_do_not_fallback() {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "completionItem/resolve",
            "params": null
        });
        let (_, tracked) = tracked_request_for(&request, 1).unwrap();
        let error = json!({
            "jsonrpc": "2.0",
            "id": 5,
            "error": { "code": -32603, "message": "Internal error" }
        });

        assert_eq!(completion_resolve_fallback(&error, &tracked), None);
    }

    #[test]
    fn proxy_id_stays_under_macos_filename_limit() {
        let long_workspace = format!("/Users/test/{}", "a".repeat(200));

        let id = hex_encode(&long_workspace);

        assert!(
            id.len() <= 255,
            "proxy_id exceeded macOS filename limit: {} bytes",
            id.len()
        );
        assert_eq!(id.len(), 40, "SHA-1 hex should always be 40 chars");
    }

    #[test]
    fn proxy_port_file_works_for_long_workdir() {
        let temp = std::env::temp_dir().join("java-proxy-long-path-test");
        let _ = fs::remove_dir_all(&temp);
        let long_workspace = temp.join("a".repeat(200));
        fs::create_dir_all(&long_workspace).unwrap();

        let proxy_id = hex_encode(long_workspace.to_string_lossy().trim_end_matches('/'));
        let port_file = long_workspace.join("proxy").join(&proxy_id);

        fs::create_dir_all(port_file.parent().unwrap()).unwrap();
        fs::write(&port_file, "3000").unwrap();

        assert!(port_file.file_name().unwrap().len() <= 255);
    }
}
