use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

const MAX_STREAM_CAPTURE_BYTES: u64 = 1_048_576;

/// Terminates the spawned process AND its entire child process tree so compilers
/// (`cargo` -> `rustc`, `dotnet`, `npx tsc`) cannot keep writing to the workspace
/// or holding stdout/stderr pipes open after a timeout.
fn kill_process_tree(child: &mut Child) {
    let pid = child.id();

    #[cfg(unix)]
    {
        // Guard against pid == 0 (never target our own process group) and pass `--`
        // so procps-ng / BSD `kill` always treats `-<pid>` as a negative PGID rather
        // than an option flag.
        if pid > 0 {
            let pgid = format!("-{}", pid);
            let _ = Command::new("kill")
                .args(["-s", "KILL", "--", &pgid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    let _ = child.kill();
    let _ = child.wait();
}

/// Captures up to `max_bytes` from `reader` and drains any remaining output into
/// `io::sink()` so child processes do not receive `SIGPIPE` when output exceeds the cap.
fn read_bounded_and_drain<R: Read>(reader: R, max_bytes: u64) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut limited = reader.take(max_bytes);
    let _ = limited.read_to_end(&mut buf);
    let mut rest = limited.into_inner();
    let _ = io::copy(&mut rest, &mut io::sink());
    buf
}

pub fn run_command_with_timeout(
    program: &str,
    args: &[&str],
    cwd: &Path,
    timeout: Duration,
) -> io::Result<Output> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        cmd.process_group(0);
    }

    let mut child = cmd.spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let out_thread = std::thread::spawn(move || {
        stdout_pipe
            .map(|s| read_bounded_and_drain(s, MAX_STREAM_CAPTURE_BYTES))
            .unwrap_or_default()
    });
    let err_thread = std::thread::spawn(move || {
        stderr_pipe
            .map(|s| read_bounded_and_drain(s, MAX_STREAM_CAPTURE_BYTES))
            .unwrap_or_default()
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None => {
                if start.elapsed() >= timeout {
                    kill_process_tree(&mut child);
                    let _ = out_thread.join();
                    let _ = err_thread.join();
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "Command '{}' timed out after {}ms (process tree terminated)",
                            program,
                            timeout.as_millis()
                        ),
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };

    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn kills_entire_process_tree_on_timeout_without_hanging_pipes() {
        let start = Instant::now();
        let res = run_command_with_timeout(
            "sh",
            &["-c", "sleep 30 & wait"],
            Path::new("."),
            Duration::from_millis(200),
        );
        let elapsed = start.elapsed();
        let err = res.expect_err("command should time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            elapsed < Duration::from_secs(5),
            "process tree kill hung for {:?}; grandchild likely survived",
            elapsed
        );
    }

    #[test]
    fn read_bounded_and_drain_caps_capture_and_drains_remainder() {
        let payload = vec![b'a'; 2048];
        let mut cursor = io::Cursor::new(payload);
        let captured = read_bounded_and_drain(&mut cursor, 512);
        assert_eq!(captured.len(), 512);
        assert_eq!(cursor.position(), 2048);
    }
}
