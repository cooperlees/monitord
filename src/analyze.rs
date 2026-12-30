//! Runs `systemd-analyze` with a time limit, for the collectors that need it.

use std::io::{Error, ErrorKind, Read, Result};
use std::process::{Command, Output, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Limit for each run, so a hung bus or PID 1 can't stall every collector.
/// Normally it takes well under a second.
const TIMEOUT: Duration = Duration::from_secs(30);

/// Run `systemd-analyze`, blocking until it exits or is killed.
pub(crate) fn run<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> Result<Output> {
    output_with_timeout(Command::new("systemd-analyze").args(args), TIMEOUT)
}

/// `Command::output()`, but killing the process once `timeout` has passed.
///
/// Not `tokio::process`, as that would add a dependency.
fn output_with_timeout(command: &mut Command, timeout: Duration) -> Result<Output> {
    fn read_all(mut pipe: impl Read + Send + 'static) -> JoinHandle<Result<Vec<u8>>> {
        std::thread::spawn(move || {
            let mut content = Vec::new();
            pipe.read_to_end(&mut content).map(|_| content)
        })
    }
    fn collect(reader: Option<JoinHandle<Result<Vec<u8>>>>) -> Result<Vec<u8>> {
        reader.map_or(Ok(Vec::new()), |reader| {
            reader
                .join()
                .unwrap_or_else(|_| Err(Error::other("output reader panicked")))
        })
    }

    let deadline = Instant::now() + timeout;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Read while it runs: it would block forever on a full pipe otherwise
    let stdout = child.stdout.take().map(read_all);
    let stderr = child.stderr.take().map(read_all);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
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
    };
    Ok(Output {
        status,
        stdout: collect(stdout)?,
        stderr: collect(stderr)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_output_with_timeout() {
        // More than a pipe holds, so this hangs unless output is read as it runs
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
}
