//! Shared subprocess plumbing for the differential test suites.
//!
//! Those suites launch generated programs as child processes. A generated
//! program that never terminates must not hang the test run indefinitely (on
//! Windows the leftover child also keeps the test executable locked), so every
//! launch goes through [`run_with_timeout`]: it bounds the wall-clock time,
//! kills and reaps an overdue child, and reports the timeout as an error that
//! the caller turns into a clear test failure.
//!
//! `tests/common/mod.rs` is pulled into each integration test crate with
//! `mod common;`; it is not a test target of its own.

// Each test crate compiles this module separately and may use only part of it.
#![allow(dead_code)]

use std::io::Read;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

/// Generous default per-invocation limit: legitimately slow programs pass,
/// while a non-terminating one fails its test after two minutes.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// How often the child's status is polled while waiting.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Resolve a timeout from an optional environment override (whole seconds),
/// falling back to `fallback` when the variable is absent or invalid.
pub fn timeout_from_env(env_var: &str, fallback: Duration) -> Duration {
    std::env::var(env_var)
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(fallback)
}

/// Owns a spawned child and guarantees it is killed and reaped when dropped,
/// including while unwinding from a panic. Without this, an early return or a
/// panic would leave the process running and holding the test executable.
struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        match self.child.as_mut() {
            Some(child) => child.try_wait(),
            None => Ok(None),
        }
    }

    /// Kill the child if it is still running, then reap it so that neither a
    /// live process nor a zombie survives this call.
    fn terminate(&mut self) {
        if let Some(mut child) = self.child.take() {
            // `try_wait` reaps an already-exited child without signalling it.
            match child.try_wait() {
                Ok(Some(_)) => {}
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
    }

    /// The child exited and was reaped; nothing is left for `Drop` to do.
    fn disarm(&mut self) {
        self.child = None;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.terminate();
    }
}

fn spawn_reader<R: Read + Send + 'static>(mut pipe: R) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    })
}

fn join_reader(handle: Option<std::thread::JoinHandle<Vec<u8>>>) -> Vec<u8> {
    handle
        .map(|handle| handle.join().unwrap_or_default())
        .unwrap_or_default()
}

/// Run `cmd` with captured stdout/stderr and a hard wall-clock `limit`.
///
/// Returns the child's [`Output`] if it exits in time. If it is still running
/// when the limit expires, the child is killed and reaped before this returns
/// `Err("subprocess exceeded N s and was killed")`, so a hanging program can
/// never leave a process behind or stall the caller.
pub fn run_with_timeout(cmd: &mut Command, limit: Duration) -> Result<Output, String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let program = cmd.get_program().to_string_lossy().into_owned();
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to spawn {:?}: {err}", program))?;

    // Drain both pipes concurrently: a chatty child must never block on a full
    // pipe buffer while we are waiting for it to exit.
    let stdout_reader = child.stdout.take().map(spawn_reader);
    let stderr_reader = child.stderr.take().map(spawn_reader);

    let mut guard = ChildGuard::new(child);
    let start = Instant::now();

    let status = loop {
        match guard.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let elapsed = start.elapsed();
                if elapsed >= limit {
                    guard.terminate();
                    join_reader(stdout_reader);
                    join_reader(stderr_reader);
                    return Err(format!(
                        "subprocess exceeded {} s and was killed",
                        limit.as_secs_f64()
                    ));
                }
                std::thread::sleep(POLL_INTERVAL.min(limit - elapsed));
            }
            Err(err) => {
                guard.terminate();
                join_reader(stdout_reader);
                join_reader(stderr_reader);
                return Err(format!("failed to wait for subprocess: {err}"));
            }
        }
    };
    guard.disarm();

    Ok(Output {
        status,
        stdout: join_reader(stdout_reader),
        stderr: join_reader(stderr_reader),
    })
}
