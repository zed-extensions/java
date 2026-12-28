pub mod http;
pub mod json_walk;
pub mod log;
pub mod navigation_cache;
pub mod user_temp;

use http::Channel;
use proxy_common::{
    contract::{JavaServer, ProxyRequest},
    fs::{write_atomically, WriteOptions},
    platform::{monitor_parent, stop_child},
    FrameWriter, PendingResponses,
};
use serde_json::Value;
use std::{
    env, fs,
    future::Future,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    process::{self, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::TcpListener,
    process::{ChildStdout, Command},
    task::JoinHandle,
    time::timeout,
};

const DRAIN_TIMEOUT: Duration = Duration::from_millis(250);

struct PortRegistration {
    path: PathBuf,
    port: String,
    lock: fs::File,
}

impl PortRegistration {
    fn publish(workdir: &Path, name: &str, port: u16) -> io::Result<Self> {
        let path = workdir.join("proxy").join(name);
        // Every process must lock the same inode across registration replacements.
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(workdir.join(".proxy-ports.lock"))?;
        let port = port.to_string();
        lock.lock()?;
        write_atomically(&path, port.as_bytes(), WriteOptions::default())?;
        lock.unlock()?;
        Ok(Self { path, port, lock })
    }
}

impl Drop for PortRegistration {
    fn drop(&mut self) {
        if self.lock.lock().is_ok()
            && fs::read_to_string(&self.path).is_ok_and(|current| current == self.port)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}
pub struct Routers {
    pub input: Pin<Box<dyn Future<Output = ()> + Send>>,
    pub output: JoinHandle<()>,
    pub shutdown: Pin<Box<dyn Future<Output = ()> + Send>>,
}

pub trait Backend: Send + 'static {
    const SERVER: JavaServer;
    /// The server starts programs that must not outlive it, such as a debugged application.
    const OWNS_PROCESS_GROUP: bool = false;
    fn add_server_args(cmd: &mut Command, _launcher: &Path, args: &[String]) -> io::Result<()> {
        cmd.args(args);
        Ok(())
    }
    fn start(
        writer: FrameWriter,
        reader: ChildStdout,
        output: FrameWriter,
        pending: Arc<PendingResponses>,
        prefix: String,
    ) -> Routers;
    fn request(channel: Channel, request: ProxyRequest) -> impl Future<Output = Value> + Send;
}

pub fn run<B: Backend>() {
    #[cfg(unix)]
    if B::OWNS_PROCESS_GROUP {
        proxy_common::platform::run_group_guard();
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let result = runtime.block_on(run_session::<B>());
    // Tokio stdin can still have a blocking read pending after the editor pump is dropped.
    runtime.shutdown_timeout(DRAIN_TIMEOUT);
    if let Err(error) = result {
        eprintln!("{:?} proxy: {error}", B::SERVER);
        process::exit(1);
    }
}

async fn run_session<B: Backend>() -> io::Result<()> {
    let (output, mut output_task) = FrameWriter::start(tokio::io::stdout());
    log::init(output.clone());

    let result = run_proxy::<B>(&output, &mut output_task).await;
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

async fn run_proxy<B: Backend>(
    output: &FrameWriter,
    output_task: &mut tokio::task::JoinHandle<io::Result<()>>,
) -> io::Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();

    if args.len() < 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Expected <workdir> <server executable> [server arguments...]",
        ));
    }

    let workdir = &args[0];
    let bin = &args[1];
    let child_args = &args[2..];

    lsp_info!(
        "{:?} proxy starting: bin={bin}, workdir={workdir}",
        B::SERVER
    );

    let workspace = env::current_dir()?;
    let proxy_id = B::SERVER.port_file_name(&workspace.to_string_lossy());

    let parent = monitor_parent();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    fs::create_dir_all(workdir)?;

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

    B::add_server_args(&mut cmd, Path::new(bin), child_args)?;
    #[cfg(unix)]
    if B::OWNS_PROCESS_GROUP {
        cmd.process_group(0);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| io::Error::new(error.kind(), format!("Failed to spawn {bin}: {error}")))?;
    let server_pid = child.id().unwrap();
    lsp_info!("{:?} process spawned (pid={server_pid})", B::SERVER);
    #[cfg(unix)]
    let _group_guard = B::OWNS_PROCESS_GROUP
        .then(|| guard_process_group(server_pid))
        .flatten();
    let _registration = match PortRegistration::publish(Path::new(workdir), &proxy_id, port) {
        Ok(registration) => registration,
        Err(error) => {
            let _ = stop_child(&mut child).await;
            return Err(error);
        }
    };
    lsp_info!("HTTP server listening on 127.0.0.1:{port}");

    let (child_stdin, mut child_writer_task) = FrameWriter::start(child.stdin.take().unwrap());
    let child_stdout = child.stdout.take().unwrap();
    let owned_id_prefix = format!("{proxy_id}-proxy-");
    let pending = Arc::new(PendingResponses::new());
    let channel = Channel::new(child_stdin.clone(), pending.clone(), proxy_id);
    let Routers {
        input,
        output: mut server_pump,
        shutdown,
    } = B::start(
        child_stdin.clone(),
        child_stdout,
        output.clone(),
        pending.clone(),
        owned_id_prefix,
    );
    let status = tokio::select! {
        status = child.wait() => Some(status),
        _ = parent => None,
        _ = input => None,
        _ = http::serve::<B>(&listener, channel) => None,
        _ = &mut child_writer_task => None,
        _ = &mut server_pump => None,
        _ = &mut *output_task => None,
    };
    let status = match status {
        Some(status) => status,
        None => stop_child(&mut child).await,
    };
    lsp_info!("{:?} process exited: {status:?}", B::SERVER);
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
        shutdown.await;
    };
    tokio::pin!(cleanup);
    if timeout(DRAIN_TIMEOUT, &mut cleanup).await.is_err() {
        stop_output.abort();
        stop_pump.abort();
        cleanup.await;
    }
    status.map(|_| ())
}

#[cfg(unix)]
fn guard_process_group(leader: u32) -> Option<proxy_common::platform::GroupGuard> {
    proxy_common::platform::GroupGuard::start(leader)
        .inspect_err(|error| lsp_warn!("Cannot guard the server's process group: {error}"))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exiting_proxy_preserves_the_replacement_registration() {
        let dir = proxy_common::test_util::unique_temp_dir("proxy-restart");
        let first = PortRegistration::publish(&dir, "workspace", 41001).unwrap();
        let second = PortRegistration::publish(&dir, "workspace", 41002).unwrap();
        drop(first);
        assert_eq!(fs::read_to_string(&second.path).unwrap(), "41002");
        drop(second);
        assert!(!dir.join("proxy/workspace").exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
