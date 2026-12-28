#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub use unix::{monitor_parent, run_group_guard, GroupGuard};
#[cfg(windows)]
pub use windows::monitor_parent;

pub async fn stop_child(
    child: &mut tokio::process::Child,
) -> std::io::Result<std::process::ExitStatus> {
    if let Some(status) = child.try_wait()? {
        return Ok(status);
    }
    // A Windows launcher may be a batch file whose JVM is a descendant of cmd.
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        let _ = tokio::process::Command::new("taskkill")
            .args(["/pid", &pid.to_string(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .status()
            .await;
    }
    if let Err(error) = child.start_kill() {
        return child.try_wait()?.ok_or(error);
    }
    child.wait().await
}
