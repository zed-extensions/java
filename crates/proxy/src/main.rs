mod completions;
mod decompile;
mod http;
mod log;
mod test_runner;

use completions::{process_completions, sanitize_resolved_completion};
use decompile::{DecompileCoordinator, Priority, RewriteJob, RewriteMode};
use proxy_common::{
    contains_subslice, encode_lsp, file_uri_to_path, parse_lsp_content,
    platform::{monitor_parent, stop_child},
    raw_has_id, AsyncLspReader, FrameWriter, PendingResponses,
};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use std::{
    collections::{HashMap, HashSet},
    env, fs, io,
    path::Path,
    process::{self, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Duration,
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

type TrackedRequests = Arc<Mutex<HashMap<Value, TrackedRequest>>>;
type ActiveRewrites = Arc<Mutex<HashMap<Value, u64>>>;
type SharedSuppressedResponses = Arc<Mutex<HashSet<Value>>>;
type LatestWorkspaceJob = Arc<Mutex<Option<u64>>>;

use tokio::{io::AsyncRead, net::TcpListener, process::Command, time::timeout};

const DRAIN_TIMEOUT: Duration = Duration::from_millis(250);

struct StdinContext {
    writer: FrameWriter,
    tracked: TrackedRequests,
    active: ActiveRewrites,
    jobs: Arc<AtomicU64>,
    decompile: DecompileCoordinator,
    output: FrameWriter,
    suppressed: SharedSuppressedResponses,
    latest_workspace: LatestWorkspaceJob,
}

struct StdoutContext {
    pending: Arc<PendingResponses>,
    tracked: TrackedRequests,
    active: ActiveRewrites,
    decompile: DecompileCoordinator,
    output: FrameWriter,
    suppressed: SharedSuppressedResponses,
    latest_workspace: LatestWorkspaceJob,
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
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let result = runtime.block_on(run());
    // Tokio stdin can still have a blocking read pending after the editor pump is dropped.
    runtime.shutdown_timeout(DRAIN_TIMEOUT);
    if let Err(error) = result {
        eprintln!("java-lsp-proxy: {error}");
        process::exit(1);
    }
}

async fn run() -> io::Result<()> {
    let (output, mut output_task) = FrameWriter::start(tokio::io::stdout());
    log::init(output.clone());

    let result = run_proxy(&output, &mut output_task).await;
    if let Err(error) = &result {
        lsp_error!("{error}");
    }
    output.close();
    if !output_task.is_finished() && timeout(DRAIN_TIMEOUT, &mut output_task).await.is_err() {
        output_task.abort();
        let _ = output_task.await;
    }
    result
}

async fn run_proxy(
    output: &FrameWriter,
    output_task: &mut tokio::task::JoinHandle<io::Result<()>>,
) -> io::Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();

    if args.len() < 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Usage: java-lsp-proxy <workdir> <bin> [args...]",
        ));
    }

    let workdir = &args[0];
    let bin = &args[1];
    let child_args = &args[2..];

    lsp_info!("java-lsp-proxy starting: bin={bin}, workdir={workdir}");

    let proxy_id = hex_encode(env::current_dir()?.to_string_lossy().trim_end_matches('/'));

    let parent = monitor_parent();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let port_dir = Path::new(workdir).join("proxy");
    fs::create_dir_all(&port_dir)?;
    let port_file = port_dir.join(&proxy_id);

    #[cfg(windows)]
    let mut cmd = if bin.ends_with(".bat") || bin.ends_with(".cmd") {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", bin]);
        cmd
    } else {
        Command::new(bin)
    };
    #[cfg(not(windows))]
    let mut cmd = Command::new(bin);

    let mut child = cmd
        .args(child_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| io::Error::new(error.kind(), format!("Failed to spawn {bin}: {error}")))?;
    lsp_info!("JDTLS process spawned (pid={})", child.id().unwrap());
    if let Err(error) = fs::write(&port_file, port.to_string()) {
        let _ = stop_child(&mut child).await;
        return Err(error);
    }
    lsp_info!("HTTP server listening on 127.0.0.1:{port}");

    let (child_stdin, mut child_writer_task) = FrameWriter::start(child.stdin.take().unwrap());
    let child_stdout = child.stdout.take().unwrap();
    let owned_id_prefix = format!("{proxy_id}-proxy-");
    let pending = Arc::new(PendingResponses::new());
    let decompile = DecompileCoordinator::new(
        child_stdin.clone(),
        Arc::clone(&pending),
        owned_id_prefix.clone(),
    );

    let job_counter = Arc::new(AtomicU64::new(1));

    // Track requests whose responses may contain jdt:// URIs so they can be
    // intercepted and rewritten.
    let tracked_ids: TrackedRequests = Arc::new(Mutex::new(HashMap::new()));
    let active_rewrites: ActiveRewrites = Arc::new(Mutex::new(HashMap::new()));
    let suppressed_responses = SharedSuppressedResponses::default();
    let latest_workspace_job = Arc::new(Mutex::new(None::<u64>));

    let stdin_context = StdinContext {
        writer: child_stdin.clone(),
        tracked: Arc::clone(&tracked_ids),
        active: Arc::clone(&active_rewrites),
        jobs: Arc::clone(&job_counter),
        decompile: decompile.clone(),
        output: output.clone(),
        suppressed: Arc::clone(&suppressed_responses),
        latest_workspace: Arc::clone(&latest_workspace_job),
    };

    let stdout_context = StdoutContext {
        pending: Arc::clone(&pending),
        tracked: Arc::clone(&tracked_ids),
        active: Arc::clone(&active_rewrites),
        decompile: decompile.clone(),
        output: output.clone(),
        suppressed: Arc::clone(&suppressed_responses),
        latest_workspace: Arc::clone(&latest_workspace_job),
    };
    let mut server_pump = tokio::spawn(run_jdtls_output(child_stdout, stdout_context));
    let status = tokio::select! {
        status = child.wait() => Some(status),
        _ = parent => None,
        _ = run_zed_input(stdin_context) => None,
        _ = http::serve(listener, child_stdin.clone(), pending.clone(), owned_id_prefix) => None,
        _ = &mut child_writer_task => None,
        _ = &mut server_pump => None,
        _ = &mut *output_task => None,
    };
    let status = match status {
        Some(status) => status,
        None => stop_child(&mut child).await,
    };
    lsp_info!("JDTLS process exited: {status:?}");
    child_stdin.close();
    child_writer_task.abort();
    // Drain final server frames and queued rewrites while stdout is writable.
    // A stalled editor must release both the router and the completion callbacks.
    let stop_pump = server_pump.abort_handle();
    let stop_output = output_task.abort_handle();
    let cleanup = async {
        if !server_pump.is_finished() {
            let _ = server_pump.await;
        }
        pending.clear();
        decompile.shutdown().await;
    };
    tokio::pin!(cleanup);
    if timeout(DRAIN_TIMEOUT, &mut cleanup).await.is_err() {
        stop_output.abort();
        stop_pump.abort();
        cleanup.await;
    }
    decompile.cleanup_cache();
    let _ = fs::remove_file(port_file);
    status.map(|_| ())
}

async fn run_zed_input(context: StdinContext) {
    let mut reader = AsyncLspReader::new(tokio::io::stdin());
    while let Ok(Some(raw)) = reader.read_message().await {
        let raw = if raw_has_id(&raw) && contains_subslice(&raw, b"jdtls_decompiled") {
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
        && !contains_subslice(raw, b"jdtls_decompiled")
    {
        return InputRoute::Forward;
    }
    let Some(message) = parse_lsp_content(raw) else {
        return InputRoute::Forward;
    };
    if message.get("method").and_then(Value::as_str) == Some("$/cancelRequest") {
        return route_zed_cancellation(context, &message).await;
    }
    // An ID in a notification payload must not turn it into an editor request.
    if message.get("id").is_some() {
        track_zed_request(context, &message);
    } else if is_decompiled_document_notification(&message) {
        return InputRoute::Consumed;
    }
    InputRoute::Forward
}

/// Rewrite `file://` document URIs that point at a cached decompiled source
/// file back to their original `jdt://` URI before forwarding to JDTLS. This is
/// what makes further navigation *inside* a decompiled class work.
fn rewrite_request_uri(raw: Vec<u8>) -> Vec<u8> {
    if !contains_subslice(&raw, b"jdtls_decompiled") {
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
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return false;
    };
    if !matches!(
        method,
        "textDocument/didOpen"
            | "textDocument/didChange"
            | "textDocument/didSave"
            | "textDocument/didClose"
    ) {
        return false;
    }

    message
        .pointer("/params/textDocument/uri")
        .and_then(Value::as_str)
        .is_some_and(|uri| uri.contains("jdtls_decompiled"))
}

async fn route_zed_cancellation(context: &StdinContext, message: &Value) -> InputRoute {
    let Some(id) = message.pointer("/params/id") else {
        return InputRoute::Forward;
    };
    let already_suppressed = context.suppressed.lock().unwrap().contains(id);
    let (tracked, active_token) =
        take_request_for_cancellation(&context.tracked, &context.active, id);
    if let Some(request) = tracked {
        clear_latest_workspace(&context.latest_workspace, request.token);
    }
    let handled_locally = active_token.is_some();
    if let Some(token) = active_token {
        clear_latest_workspace(&context.latest_workspace, token);
        context.decompile.cancel(token);
        let _ = context.output.send_value(&request_canceled(id)).await;
    }

    if handled_locally || already_suppressed {
        InputRoute::Consumed
    } else {
        InputRoute::Forward
    }
}

fn track_zed_request(context: &StdinContext, message: &Value) {
    let token = context.jobs.fetch_add(1, Ordering::Relaxed);
    let Some((id, request)) = tracked_request_for(message, token) else {
        return;
    };
    if request.method == "workspace/symbol" {
        supersede_workspace_job(context, token);
    }

    let (previous, active_token) = {
        let mut tracked = context.tracked.lock().unwrap();
        let mut active = context.active.lock().unwrap();
        let previous = tracked.insert(id.clone(), request);
        let active_token = active.remove(&id);
        (previous, active_token)
    };
    if let Some(previous) = previous {
        clear_latest_workspace(&context.latest_workspace, previous.token);
    }
    if let Some(active_token) = active_token {
        context.decompile.cancel(active_token);
    }
}

fn supersede_workspace_job(context: &StdinContext, token: u64) {
    let previous = context.latest_workspace.lock().unwrap().replace(token);
    let Some(previous) = previous else {
        return;
    };
    let (suppressed, active) = retire_request_token(&context.tracked, &context.active, previous);
    if let Some(id) = suppressed {
        context.suppressed.lock().unwrap().insert(id.clone());
        context.writer.cancel(&id);
    }
    if active {
        context.decompile.cancel(previous);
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
    if (context.tracked.lock().unwrap().is_empty()
        && context.suppressed.lock().unwrap().is_empty()
        && !context.pending.has_owned_ids())
        || !raw_has_id(&raw)
    {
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
    if message
        .get("id")
        .is_some_and(|id| context.suppressed.lock().unwrap().remove(id))
    {
        return OutputRoute::Consumed;
    }
    let Some(id) = message.get("id").cloned() else {
        return OutputRoute::Raw(raw);
    };
    let request = context.tracked.lock().unwrap().get(&id).cloned();
    let Some(request) = request else {
        return OutputRoute::Raw(raw);
    };

    route_tracked_response(context, raw, message, id, request).await
}

async fn route_tracked_response(
    context: &StdoutContext,
    raw: Vec<u8>,
    mut message: Value,
    id: Value,
    request: TrackedRequest,
) -> OutputRoute {
    if let Some(fallback) = completion_resolve_fallback(&message, &request) {
        remove_tracked_request(&context.tracked, &id, request.token);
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
        remove_tracked_request(&context.tracked, &id, request.token);
        clear_latest_workspace(&context.latest_workspace, request.token);
        return OutputRoute::Raw(raw);
    }
    if request.rewrite == RewriteKind::Completion {
        remove_tracked_request(&context.tracked, &id, request.token);
        return if process_completions(&mut message) {
            OutputRoute::Value(message)
        } else {
            OutputRoute::Raw(raw)
        };
    }
    // A Unicode escape can spell part of the scheme; the colon also matches escaped slashes.
    if !contains_subslice(&raw, b"jdt:") && !contains_subslice(&raw, br"\u") {
        remove_tracked_request(&context.tracked, &id, request.token);
        clear_latest_workspace(&context.latest_workspace, request.token);
        return if request.method == "completionItem/resolve"
            && sanitize_resolved_completion(&mut message)
        {
            OutputRoute::Value(message)
        } else {
            OutputRoute::Raw(raw)
        };
    }

    queue_rewrite_response(context, raw, message, id, request).await
}

async fn queue_rewrite_response(
    context: &StdoutContext,
    raw: Vec<u8>,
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
    let workspace_job = (request.method == "workspace/symbol")
        .then(|| (Arc::clone(&context.latest_workspace), request.token));
    if !activate_rewrite(&context.tracked, &context.active, &id, request.token) {
        return OutputRoute::Raw(raw);
    }
    if context.decompile.is_canceled(request.token) {
        context.active.lock().unwrap().remove(&id);
        context.decompile.consume_cancellation(request.token);
        clear_latest_workspace(&context.latest_workspace, request.token);
        return OutputRoute::Consumed;
    }

    let token = request.token;
    let output = context.output.clone();
    let active = Arc::clone(&context.active);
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
                let owns_response = active.lock().unwrap().remove(&id) == Some(token);
                completion_coordinator.consume_cancellation(token);
                if owns_response {
                    let _ = output.send_value(&message).await;
                }
                if let Some((latest, token)) = workspace_job {
                    clear_latest_workspace(&latest, token);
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

fn hex_encode(s: &str) -> String {
    hex::encode(Sha1::digest(s.as_bytes()))
}

fn clear_latest_workspace(latest: &Mutex<Option<u64>>, token: u64) {
    let mut latest = latest.lock().unwrap();
    if *latest == Some(token) {
        *latest = None;
    }
}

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

fn take_request_for_cancellation(
    tracked: &Mutex<HashMap<Value, TrackedRequest>>,
    active: &Mutex<HashMap<Value, u64>>,
    id: &Value,
) -> (Option<TrackedRequest>, Option<u64>) {
    let mut tracked = tracked.lock().unwrap();
    let mut active = active.lock().unwrap();
    (tracked.remove(id), active.remove(id))
}

fn retire_request_token(
    tracked: &Mutex<HashMap<Value, TrackedRequest>>,
    active: &Mutex<HashMap<Value, u64>>,
    token: u64,
) -> (Option<Value>, bool) {
    let mut tracked = tracked.lock().unwrap();
    let mut active = active.lock().unwrap();
    let tracked_id = tracked
        .iter()
        .find_map(|(id, request)| (request.token == token).then(|| id.clone()));
    if let Some(id) = &tracked_id {
        tracked.remove(id);
    }
    let active_id = active
        .iter()
        .find_map(|(id, active_token)| (*active_token == token).then(|| id.clone()));
    if let Some(id) = &active_id {
        active.remove(id);
    }
    (tracked_id, active_id.is_some())
}

fn activate_rewrite(
    tracked: &Mutex<HashMap<Value, TrackedRequest>>,
    active: &Mutex<HashMap<Value, u64>>,
    id: &Value,
    token: u64,
) -> bool {
    let mut tracked = tracked.lock().unwrap();
    let mut active = active.lock().unwrap();
    if tracked.get(id).map(|request| request.token) != Some(token) {
        return false;
    }
    tracked.remove(id);
    active.insert(id.clone(), token);
    true
}

fn remove_tracked_request(tracked: &Mutex<HashMap<Value, TrackedRequest>>, id: &Value, token: u64) {
    let mut tracked = tracked.lock().unwrap();
    if tracked.get(id).map(|request| request.token) == Some(token) {
        tracked.remove(id);
    }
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
        tracked: TrackedRequests,
        active: ActiveRewrites,
        suppressed: SharedSuppressedResponses,
        latest_workspace: LatestWorkspaceJob,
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
                tracked: Arc::new(Mutex::new(HashMap::new())),
                active: Arc::new(Mutex::new(HashMap::new())),
                suppressed: SharedSuppressedResponses::default(),
                latest_workspace: Arc::new(Mutex::new(None)),
                decompile,
                output: FrameWriter::start(tokio::io::sink()).0,
            }
        }

        fn stdin_context(&self) -> StdinContext {
            StdinContext {
                writer: self.writer.clone(),
                tracked: Arc::clone(&self.tracked),
                active: Arc::clone(&self.active),
                jobs: Arc::clone(&self.jobs),
                decompile: self.decompile.clone(),
                output: self.output.clone(),
                suppressed: Arc::clone(&self.suppressed),
                latest_workspace: Arc::clone(&self.latest_workspace),
            }
        }

        fn stdout_context(&self) -> StdoutContext {
            StdoutContext {
                pending: Arc::clone(&self.pending),
                tracked: Arc::clone(&self.tracked),
                active: Arc::clone(&self.active),
                decompile: self.decompile.clone(),
                output: self.output.clone(),
                suppressed: Arc::clone(&self.suppressed),
                latest_workspace: Arc::clone(&self.latest_workspace),
            }
        }
    }

    fn frame(value: &Value) -> Vec<u8> {
        encode_lsp(value).into_bytes()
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
            fixture.tracked.lock().unwrap().get(&json!(7)),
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
        assert!(fixture.tracked.lock().unwrap().is_empty());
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
                    "uri": "file:///tmp/jdtls_decompiled/session_x/uri_y/String.java"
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
                    "uri": "file:///tmp/jdtls_decompiled/session_x/uri_y/String.java"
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
                    "uri": "file:///tmp/jdtls_decompiled/session_x/uri_y/String.java",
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
        fixture.tracked.lock().unwrap().insert(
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
        assert!(fixture.tracked.lock().unwrap().is_empty());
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
            .suppressed
            .lock()
            .unwrap()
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
            .suppressed
            .lock()
            .unwrap()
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
            track_zed_request(&input, &json!({"id":1, "method":method}));
            let raw = frame(&json!({"id":1,"result":result}));
            assert_eq!(
                route_jdtls_message(&output, raw.clone()).await,
                OutputRoute::Raw(raw)
            );
            assert!(fixture.tracked.lock().unwrap().is_empty());
            assert!(output.latest_workspace.lock().unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn escaped_jdt_scheme_still_reaches_the_decompiler() {
        let fixture = RoutingFixture::new();
        let input = fixture.stdin_context();
        let output = fixture.stdout_context();
        track_zed_request(&input, &json!({"id":2,"method":"textDocument/definition"}));
        let body = r#"{"id":2,"result":{"uri":"\u006adt:\/\/contents/A.class"}}"#;
        let raw = format!("Content-Length: {}\r\n\r\n{body}", body.len()).into_bytes();
        assert_eq!(
            route_jdtls_message(&output, raw).await,
            OutputRoute::Consumed
        );
        assert!(fixture.tracked.lock().unwrap().is_empty());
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

    #[test]
    fn activating_rewrite_moves_request_atomically() {
        let id = json!(9);
        let tracked = Mutex::new(HashMap::from([(
            id.clone(),
            TrackedRequest::new(44, "textDocument/definition", RewriteKind::Locations, None),
        )]));
        let active = Mutex::new(HashMap::new());

        assert!(activate_rewrite(&tracked, &active, &id, 44));
        assert!(tracked.lock().unwrap().is_empty());
        assert_eq!(active.lock().unwrap().get(&id), Some(&44));
    }

    #[test]
    fn retiring_tracked_request_returns_id_for_late_suppression() {
        let id = json!("workspace-1");
        let tracked = Mutex::new(HashMap::from([(
            id.clone(),
            TrackedRequest::new(45, "workspace/symbol", RewriteKind::Locations, None),
        )]));
        let active = Mutex::new(HashMap::new());

        assert_eq!(
            retire_request_token(&tracked, &active, 45),
            (Some(id), false)
        );
        assert!(tracked.lock().unwrap().is_empty());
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

    #[test]
    fn cancellation_removes_unanswered_tracking_state() {
        let id = json!("hover-1");
        let tracked = Mutex::new(HashMap::from([(
            id.clone(),
            TrackedRequest::new(46, "textDocument/hover", RewriteKind::Documentation, None),
        )]));
        let active = Mutex::new(HashMap::new());

        let (request, active_token) = take_request_for_cancellation(&tracked, &active, &id);

        assert_eq!(request.map(|request| request.token), Some(46));
        assert_eq!(active_token, None);
        assert!(tracked.lock().unwrap().is_empty());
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
