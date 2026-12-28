use std::{
    env,
    future::Future,
    io::{self, Read},
    os::unix::process::CommandExt,
    process::{self, ChildStdin, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const GROUP_GUARD_ARGUMENT: &str = "--guard-process-group";
const LEADER_EXIT_GRACE: Duration = Duration::from_secs(10);
const GROUP_EXIT_GRACE: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

pub fn monitor_parent() -> impl Future<Output = ()> {
    let parent = unsafe { libc::getppid() };
    async move {
        // POSIX reparents the proxy when its original parent terminates.
        while unsafe { libc::getppid() } == parent {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }
}

/// A second copy of this program that stops the process group of a server once this
/// process is gone, however it ended. The editor kills the proxy right after `exit`, so
/// the proxy cannot stop what the server left behind, such as a debugged program.
pub struct GroupGuard {
    _open_while_alive: ChildStdin,
}

impl GroupGuard {
    pub fn start(leader: u32) -> io::Result<Self> {
        let mut guard = Command::new(env::current_exe()?)
            .args([GROUP_GUARD_ARGUMENT, &leader.to_string()])
            .stdin(Stdio::piped())
            // Not the editor's pipes: it waits for them to close.
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        let stdin = guard.stdin.take().expect("the guard's stdin is piped");
        Ok(Self {
            _open_while_alive: stdin,
        })
    }
}

/// Does the work of a [`GroupGuard`] and exits, when this process was started as one.
pub fn run_group_guard() {
    let arguments: Vec<String> = env::args().skip(1).collect();
    let [flag, leader] = arguments.as_slice() else {
        return;
    };
    if flag != GROUP_GUARD_ARGUMENT {
        return;
    }
    let Ok(leader) = leader.parse() else {
        process::exit(2);
    };
    let _ = io::stdin().lock().read_to_end(&mut Vec::new());
    stop_group(leader, LEADER_EXIT_GRACE, GROUP_EXIT_GRACE);
    process::exit(0);
}

fn stop_group(leader: libc::pid_t, leader_grace: Duration, group_grace: Duration) {
    // 0 and 1 would signal the guard's own group or every process.
    if leader <= 1 {
        return;
    }
    wait_until(leader_grace, || unsafe { libc::kill(leader, 0) } != 0);
    let signal = |signal| unsafe { libc::killpg(leader, signal) } == 0;
    if signal(libc::SIGTERM) && !wait_until(group_grace, || !signal(0)) {
        signal(libc::SIGKILL);
    }
}

fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(POLL_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    const NO_GRACE: Duration = Duration::ZERO;

    fn is_gone(pid: libc::pid_t) -> bool {
        wait_until(
            Duration::from_secs(5),
            || unsafe { libc::kill(pid, 0) } != 0,
        )
    }

    /// A group whose leader has exited and left `program` running; `ready_lines` are
    /// read from the program before this returns.
    fn group_with_a_program_left_behind(
        program: &str,
        ready_lines: usize,
    ) -> (libc::pid_t, libc::pid_t) {
        let mut leader = Command::new("sh")
            .args(["-c", &format!("{program} & echo $!")])
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let lines: Vec<String> = BufReader::new(leader.stdout.take().unwrap())
            .lines()
            .take(ready_lines + 1)
            .map(Result::unwrap)
            .collect();
        leader.wait().unwrap();
        let program = lines.iter().find_map(|line| line.parse().ok()).unwrap();
        (leader.id() as libc::pid_t, program)
    }

    #[test]
    fn a_program_the_server_left_behind_is_stopped() {
        let (group, program) = group_with_a_program_left_behind("sleep 60", 0);
        assert_eq!(unsafe { libc::kill(program, 0) }, 0);
        stop_group(group, NO_GRACE, GROUP_EXIT_GRACE);
        assert!(is_gone(program));
    }

    #[test]
    fn a_program_that_ignores_the_request_is_killed() {
        let ignoring = "sh -c 'trap \"\" TERM; echo ready; sleep 60'";
        let (group, program) = group_with_a_program_left_behind(ignoring, 1);
        let grace = Duration::from_millis(300);
        let started = Instant::now();
        stop_group(group, NO_GRACE, grace);
        assert!(started.elapsed() >= grace);
        assert!(is_gone(program));
    }

    #[test]
    fn a_server_that_does_not_exit_is_stopped_with_its_group() {
        let mut server = Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        stop_group(
            server.id() as libc::pid_t,
            Duration::from_millis(100),
            GROUP_EXIT_GRACE,
        );
        assert!(!server.wait().unwrap().success());
    }

    #[test]
    fn a_group_that_is_gone_is_left_alone() {
        let (group, program) = group_with_a_program_left_behind("true", 0);
        assert!(is_gone(program));
        stop_group(group, NO_GRACE, GROUP_EXIT_GRACE);
    }
}
