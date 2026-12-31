//! Runs `systemd-analyze` with a time limit, for the collectors that need it.

use std::io::{Error, ErrorKind, Read, Result};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Limit for each run, so a hung bus or PID 1 can't stall every collector.
/// Normally it takes well under a second.
const TIMEOUT: Duration = Duration::from_secs(30);

/// Run `systemd-analyze`, blocking until it exits or is killed.
pub(crate) fn run<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> Result<Output> {
    output_with_timeout(Command::new("systemd-analyze").args(args), TIMEOUT)
}

/// `Command::output()`, but killing the process once `timeout` has passed, and
/// not waiting for processes it leaves behind.
///
/// `systemd-analyze verify` leaves some: for `shutdown.target` and units that
/// pull it in, systemd forks a detached `sync()`. Those inherit stdout and
/// stderr, so reading until EOF would wait for every disk to be flushed, which
/// takes minutes on a slow, busy one. Hence sockets: unlike for pipes, std can
/// make them non-blocking.
///
/// Not `tokio::process`, as that would add a dependency.
fn output_with_timeout(command: &mut Command, timeout: Duration) -> Result<Output> {
    fn output_socket() -> Result<(UnixStream, Stdio)> {
        let (ours, theirs) = UnixStream::pair()?;
        ours.set_nonblocking(true)?;
        Ok((ours, OwnedFd::from(theirs).into()))
    }
    fn read_available(socket: &mut UnixStream, content: &mut Vec<u8>) -> Result<()> {
        match socket.read_to_end(content) {
            // What was read before this error is in `content`
            Err(err) if err.kind() != ErrorKind::WouldBlock => Err(err),
            _ => Ok(()),
        }
    }

    let deadline = Instant::now() + timeout;
    let (mut stdout_socket, child_stdout) = output_socket()?;
    let (mut stderr_socket, child_stderr) = output_socket()?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(child_stdout)
        .stderr(child_stderr)
        .spawn()?;
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    loop {
        // Before reading: once it exited, all it wrote is there to be read
        let exited = child.try_wait()?;
        read_available(&mut stdout_socket, &mut stdout)?;
        read_available(&mut stderr_socket, &mut stderr)?;
        if let Some(status) = exited {
            return Ok(Output {
                status,
                stdout,
                stderr,
            });
        }
        if Instant::now() >= deadline {
            // Fails only if it exited just now; either way wait() reaps it
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::new(
                ErrorKind::TimedOut,
                format!("did not finish within {timeout:?}"),
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_output_with_timeout() {
        // More than a socket holds, so this hangs unless output is read as it runs
        let output = output_with_timeout(
            Command::new("sh").args(["-c", "head -c 300000 /dev/zero; echo oops >&2; exit 3"]),
            Duration::from_secs(20),
        )
        .expect("command finishes");
        assert_eq!(output.stdout.len(), 300_000);
        assert_eq!(output.stderr, b"oops\n");
        assert_eq!(output.status.code(), Some(3));

        let started = Instant::now();
        let err = output_with_timeout(Command::new("sleep").arg("60"), Duration::from_millis(50))
            .expect_err("command is killed");
        assert_eq!(err.kind(), ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn test_output_ignores_processes_left_behind() {
        let started = Instant::now();
        let output = output_with_timeout(
            Command::new("sh").args(["-c", "sleep 20 & echo out; echo err >&2"]),
            Duration::from_secs(15),
        )
        .expect("command finishes");
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(output.stdout, b"out\n");
        assert_eq!(output.stderr, b"err\n");
    }
}
