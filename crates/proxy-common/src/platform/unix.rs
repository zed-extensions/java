use std::{future::Future, time::Duration};

pub fn monitor_parent() -> impl Future<Output = ()> {
    let parent = unsafe { libc::getppid() };
    async move {
        // POSIX reparents the proxy when its original parent terminates.
        while unsafe { libc::getppid() } == parent {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }
}
