//! Bounded, in-memory capture of credential discovery output. Waiting for
//! process exit before draining stdout can deadlock on a full pipe. Waiting
//! indefinitely for EOF after exit can also hang when another process still
//! has a copy of the writer.

use super::GithubAuthReason as Reason;
use std::io::{self, Read};
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

pub(super) struct Response {
    pub(super) status: ExitStatus,
    pub(super) stdout: Vec<u8>,
}

pub(super) fn capture(
    mut command: Command,
    limit: usize,
    timeout: Duration,
) -> Result<Response, Reason> {
    let deadline = Instant::now() + timeout;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => Reason::GhUnavailable,
            _ => Reason::GhCommandFailed,
        })?;
    let result = read_and_reap(&mut child, limit, deadline);
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn read_and_reap(child: &mut Child, limit: usize, deadline: Instant) -> Result<Response, Reason> {
    let pipe = child.stdout.take().ok_or(Reason::GhCommandFailed)?;
    let stdout = read_stdout(pipe, limit, deadline)?;
    // A child can close its stdout early and continue running.
    loop {
        let left = remaining(deadline)?;
        match child.try_wait().map_err(|_| Reason::GhCommandFailed)? {
            Some(status) => return Ok(Response { status, stdout }),
            None => std::thread::sleep(left.min(Duration::from_millis(5))),
        }
    }
}

fn remaining(deadline: Instant) -> Result<Duration, Reason> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or(Reason::GhTimedOut)
}

#[cfg(unix)]
fn read_stdout(mut pipe: ChildStdout, limit: usize, deadline: Instant) -> Result<Vec<u8>, Reason> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

    let flags = fcntl_getfl(&pipe).map_err(|_| Reason::GhCommandFailed)?;
    fcntl_setfl(&pipe, flags | OFlags::NONBLOCK).map_err(|_| Reason::GhCommandFailed)?;
    let mut output = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let left = remaining(deadline)?;
        match pipe.read(&mut buffer) {
            Ok(0) => return Ok(output),
            Ok(n) if n > limit - output.len() => return Err(Reason::GhMalformedOutput),
            Ok(n) => output.extend_from_slice(&buffer[..n]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let mut fds = [PollFd::new(&pipe, PollFlags::IN)];
                let timeout = Timespec::try_from(left).map_err(|_| Reason::GhCommandFailed)?;
                match poll(&mut fds, Some(&timeout)) {
                    Ok(0) => return Err(Reason::GhTimedOut),
                    Ok(_) | Err(rustix::io::Errno::INTR) => continue,
                    Err(_) => return Err(Reason::GhCommandFailed),
                }
            }
            Err(_) => return Err(Reason::GhCommandFailed),
        }
    }
}

// Anonymous pipes are blocking on Windows. Keep both the byte budget and
// the caller's deadline independent of a delayed EOF on the reader thread.
#[cfg(not(unix))]
fn read_stdout(pipe: ChildStdout, limit: usize, deadline: Instant) -> Result<Vec<u8>, Reason> {
    use std::sync::mpsc::{RecvTimeoutError, sync_channel};

    let (send, receive) = sync_channel(1);
    std::thread::Builder::new()
        .name("gh-stdout".into())
        .spawn(move || {
            let mut output = Vec::new();
            let result = match pipe.take(limit as u64 + 1).read_to_end(&mut output) {
                Ok(n) if n > limit => Err(Reason::GhMalformedOutput),
                Ok(_) => Ok(output),
                Err(_) => Err(Reason::GhCommandFailed),
            };
            let _ = send.send(result);
        })
        .map_err(|_| Reason::GhCommandFailed)?;
    receive
        .recv_timeout(remaining(deadline)?)
        .map_err(|error| match error {
            RecvTimeoutError::Timeout => Reason::GhTimedOut,
            RecvTimeoutError::Disconnected => Reason::GhCommandFailed,
        })?
}

#[cfg(test)]
mod tests {
    use super::*;

    // Use this test executable to exercise native pipes on both Windows and
    // Unix, independently of a shell, network credentials, or an installed gh.
    #[test]
    fn native_child_output_has_an_exact_byte_limit() -> anyhow::Result<()> {
        let executable = std::env::current_exe()?;
        let listing = || {
            let mut command = Command::new(&executable);
            command.args(["--list", "--format", "terse", "--color", "never"]);
            command
        };
        let expected = listing().output()?;
        assert!(expected.status.success() && !expected.stdout.is_empty());
        let size = expected.stdout.len();
        let timeout = Duration::from_secs(5);
        let response = capture(listing(), size, timeout)
            .map_err(|reason| anyhow::anyhow!("listing failed: {reason:?}"))?;
        assert_eq!(response.stdout, expected.stdout);
        assert!(matches!(
            capture(listing(), size - 1, timeout),
            Err(Reason::GhMalformedOutput)
        ));
        Ok(())
    }

    #[test]
    fn native_child_cannot_hold_the_caller_past_deadline() -> anyhow::Result<()> {
        const MARKER: &str = "SHIPLOG_TEST_SILENT_CHILD";
        if std::env::var_os(MARKER).is_some() {
            std::thread::sleep(Duration::from_secs(3));
            return Ok(());
        }
        let mut child = Command::new(std::env::current_exe()?);
        child.env(MARKER, "1").args([
            "--exact",
            "github_auth::command::tests::native_child_cannot_hold_the_caller_past_deadline",
        ]);
        let start = Instant::now();
        let result = capture(child, 4096, Duration::from_millis(200));
        assert!(matches!(result, Err(Reason::GhTimedOut)));
        assert!(start.elapsed() < Duration::from_secs(2));
        Ok(())
    }

    #[cfg(unix)]
    fn shell(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .args(["-c", script]);
        command
    }

    #[cfg(unix)]
    #[test]
    fn drains_more_than_a_pipe_and_accepts_exact_limit() -> anyhow::Result<()> {
        let result = capture(
            shell("head -c 262144 /dev/zero"),
            262144,
            Duration::from_secs(4),
        )
        .map_err(|reason| anyhow::anyhow!("failed to read stdout: {reason:?}"))?;
        assert!(result.status.success());
        assert_eq!(result.stdout.len(), 262144);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_first_byte_over_limit() {
        let result = capture(shell("printf 123456789"), 8, Duration::from_secs(4));
        assert!(matches!(result, Err(Reason::GhMalformedOutput)));
    }

    #[cfg(unix)]
    #[test]
    fn deadline_covers_both_inherited_pipe_and_eof_before_exit() {
        for script in ["sleep 2 & exit 0", "exec 1>&-; exec sleep 2"] {
            let start = Instant::now();
            let result = capture(shell(script), 4096, Duration::from_millis(150));
            assert!(matches!(result, Err(Reason::GhTimedOut)));
            assert!(start.elapsed() < Duration::from_millis(1500));
        }
    }
}
