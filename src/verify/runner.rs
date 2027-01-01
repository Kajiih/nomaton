//! Direct (no-shell) oracle subprocess execution with bounded tail capture and process-group teardown.

use std::collections::VecDeque;
use std::fs;
use std::io::{self, Read};
#[cfg(unix)]
use std::num::NonZeroU32;
#[cfg(unix)]
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use rustix::io::Errno;
#[cfg(unix)]
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};

use crate::ipc::{OracleExitStatus, OracleResult, OracleSpawnError};
use crate::model::{NomatonError, OracleCommand};

const POLL_INTERVAL: Duration = Duration::from_millis(20);
const TERM_GRACE_PERIOD: Duration = Duration::from_millis(60);
const PIPE_JOIN_GRACE: Duration = Duration::from_millis(200);
const PIPE_CHUNK_BYTES: usize = 8192;
const TRUNCATED_PREFIX: &str = "[truncated]\n";

/// Maximum bytes retained per stdout/stderr stream (including the truncation prefix).
pub const MAX_ORACLE_OUTPUT_BYTES: usize = 1024 * 1024;
const MAX_TAIL_PAYLOAD_BYTES: usize = MAX_ORACLE_OUTPUT_BYTES - TRUNCATED_PREFIX.len();

/// Runs `command` directly (no shell) inside `workspace_dir` with a hard `timeout`.
///
/// Captures `stdout` and `stderr` into shared rolling tail buffers so output
/// emitted prior to a timeout is preserved even if a descendant keeps the pipe open.
/// Actual OS spawn failures are returned as `Ok(OracleResult)` with
/// [`OracleExitStatus::SpawnFailed`]; post-spawn OS errors propagate as `Err`.
///
/// # Errors
/// Returns [`NomatonError::Io`] on post-spawn wait/reap failures.
pub fn run_oracle_command(
    command: &OracleCommand,
    workspace_dir: &Path,
    timeout: Duration,
) -> Result<OracleResult, NomatonError> {
    let workspace_meta = fs::metadata(workspace_dir)?;
    if !workspace_meta.is_dir() {
        return Err(NomatonError::Io(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!(
                "oracle workspace `{}` is not a directory",
                workspace_dir.display()
            ),
        )));
    }
    let mut builder = Command::new(&command.program);
    builder
        .args(&command.args)
        .current_dir(workspace_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    builder.process_group(0);
    let mut child = match builder.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Ok(OracleResult {
                command_name: command.name.clone(),
                status: OracleExitStatus::SpawnFailed {
                    message: error.to_string(),
                    spawn_error: classify_spawn_error(&error),
                },
                stdout: String::new(),
                stderr: error.to_string(),
                truncated: false,
                kind: command.kind,
            });
        }
    };

    let stdout_pipe = spawn_pipe_reader(child.stdout.take());
    let stderr_pipe = spawn_pipe_reader(child.stderr.take());

    #[cfg(unix)]
    let status = wait_unix_child_and_drain(&mut child, &stdout_pipe, &stderr_pipe, timeout)?;
    #[cfg(not(unix))]
    let status = wait_non_unix_child_and_drain(&mut child, &stdout_pipe, &stderr_pipe, timeout)?;

    let stdout = stdout_pipe
        .buffer
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .render();
    let stderr = stderr_pipe
        .buffer
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .render();

    Ok(OracleResult {
        command_name: command.name.clone(),
        status,
        stdout: stdout.text,
        stderr: stderr.text,
        truncated: stdout.truncated || stderr.truncated,
        kind: command.kind,
    })
}

struct PipeCapture {
    buffer: Arc<Mutex<RollingTail>>,
    done: mpsc::Receiver<()>,
}

#[derive(Default)]
struct RollingTail {
    bytes: VecDeque<u8>,
    truncated: bool,
}

impl RollingTail {
    fn push(&mut self, slice: &[u8]) {
        if slice.len() > MAX_TAIL_PAYLOAD_BYTES {
            self.bytes.clear();
            self.bytes
                .extend(&slice[slice.len() - MAX_TAIL_PAYLOAD_BYTES..]);
            self.truncated = true;
            return;
        }
        let overflow = self
            .bytes
            .len()
            .saturating_add(slice.len())
            .saturating_sub(MAX_TAIL_PAYLOAD_BYTES);
        if overflow > 0 {
            self.bytes.drain(..overflow);
            self.truncated = true;
        }
        self.bytes.extend(slice);
    }

    fn render(&self) -> RenderedTail {
        let raw: Vec<u8> = self.bytes.iter().copied().collect();
        if !self.truncated {
            let decoded = String::from_utf8_lossy(&raw);
            if decoded.len() <= MAX_ORACLE_OUTPUT_BYTES {
                return RenderedTail {
                    text: decoded.into_owned(),
                    truncated: false,
                };
            }
            return RenderedTail {
                text: format_truncated_tail(&decoded),
                truncated: true,
            };
        }
        let search_end = raw.len().saturating_sub(1);
        let start = raw[..search_end]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or_else(
                || {
                    raw.iter()
                        .position(|&byte| (byte & 0b1100_0000) != 0b1000_0000)
                        .unwrap_or(raw.len())
                },
                |newline_pos| newline_pos + 1,
            );
        let tail = String::from_utf8_lossy(&raw[start..]);
        RenderedTail {
            text: format_truncated_tail(&tail),
            truncated: true,
        }
    }
}

fn format_truncated_tail(tail: &str) -> String {
    let mut start = tail.len().saturating_sub(MAX_TAIL_PAYLOAD_BYTES);
    while start < tail.len() && !tail.is_char_boundary(start) {
        start += 1;
    }
    format!("{TRUNCATED_PREFIX}{}", &tail[start..])
}

struct RenderedTail {
    text: String,
    truncated: bool,
}

fn spawn_pipe_reader<R: Read + Send + 'static>(pipe: Option<R>) -> PipeCapture {
    let buffer = Arc::new(Mutex::new(RollingTail::default()));
    let shared = Arc::clone(&buffer);
    let (sender, done) = mpsc::channel();
    thread::spawn(move || {
        read_pipe_into(pipe, &shared);
        let _ = sender.send(());
    });
    PipeCapture { buffer, done }
}

fn read_pipe_into<R: Read>(pipe: Option<R>, shared: &Mutex<RollingTail>) {
    let Some(mut reader) = pipe else {
        return;
    };
    let mut chunk = [0u8; PIPE_CHUNK_BYTES];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                shared
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(&chunk[..count]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

fn classify_spawn_error(error: &io::Error) -> Option<OracleSpawnError> {
    match error.kind() {
        io::ErrorKind::NotFound => Some(OracleSpawnError::NotFound),
        io::ErrorKind::PermissionDenied => Some(OracleSpawnError::PermissionDenied),
        _ => None,
    }
}

#[cfg(unix)]
fn wait_unix_child_and_drain(
    child: &mut Child,
    stdout_pipe: &PipeCapture,
    stderr_pipe: &PipeCapture,
    timeout: Duration,
) -> Result<OracleExitStatus, NomatonError> {
    let pgid = i32::try_from(child.id()).ok().and_then(Pid::from_raw);
    let started = Instant::now();
    let timed_out = loop {
        if let Some(pid) = pgid {
            if wait_exited_without_reaping(pid)? {
                break false;
            }
        } else if let Some(exit_status) = child.try_wait()? {
            let _ = stdout_pipe.done.recv_timeout(PIPE_JOIN_GRACE);
            let _ = stderr_pipe.done.recv_timeout(PIPE_JOIN_GRACE);
            return Ok(map_exit_status(exit_status));
        }
        if started.elapsed() >= timeout {
            break true;
        }
        thread::sleep(POLL_INTERVAL);
    };

    if timed_out {
        // Keep `child` unreaped until after SIGKILL so the kernel cannot reuse its PGID.
        terminate_process_group_unreaped(pgid, child);
        let _ = stdout_pipe.done.recv_timeout(PIPE_JOIN_GRACE);
        let _ = stderr_pipe.done.recv_timeout(PIPE_JOIN_GRACE);
        let _ = child.wait();
        return Ok(OracleExitStatus::TimedOut);
    }

    let remaining = timeout.saturating_sub(started.elapsed());
    let grace = PIPE_JOIN_GRACE.min(remaining.max(Duration::from_millis(50)));
    let stdout_done = stdout_pipe.done.recv_timeout(grace).is_ok();
    let stderr_done = stderr_pipe.done.recv_timeout(grace).is_ok();
    if (!stdout_done || !stderr_done)
        && let Some(pid) = pgid
    {
        // Leader is still unreaped, so its PGID cannot have been recycled before SIGKILL.
        let _ = kill_process_group(pid, Signal::KILL);
        let _ = stdout_pipe.done.recv_timeout(PIPE_JOIN_GRACE);
        let _ = stderr_pipe.done.recv_timeout(PIPE_JOIN_GRACE);
    }
    Ok(map_exit_status(child.wait()?))
}

#[cfg(unix)]
fn wait_exited_without_reaping(pid: Pid) -> Result<bool, NomatonError> {
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    loop {
        match waitid(WaitId::Pid(pid), options) {
            Ok(status) => return Ok(status.is_some()),
            Err(Errno::INTR) => {}
            Err(errno) => return Err(NomatonError::Io(io::Error::from(errno))),
        }
    }
}

#[cfg(unix)]
fn terminate_process_group_unreaped(pgid: Option<Pid>, child: &mut Child) {
    if let Some(pid) = pgid {
        let _ = kill_process_group(pid, Signal::TERM);
        thread::sleep(TERM_GRACE_PERIOD);
        let _ = kill_process_group(pid, Signal::KILL);
    }
    let _ = child.kill();
}

#[cfg(not(unix))]
fn wait_non_unix_child_and_drain(
    child: &mut Child,
    stdout_pipe: &PipeCapture,
    stderr_pipe: &PipeCapture,
    timeout: Duration,
) -> Result<OracleExitStatus, NomatonError> {
    let started = Instant::now();
    let status = loop {
        if let Some(exit_status) = child.try_wait()? {
            break map_exit_status(exit_status);
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            break OracleExitStatus::TimedOut;
        }
        thread::sleep(POLL_INTERVAL);
    };
    let _ = stdout_pipe.done.recv_timeout(PIPE_JOIN_GRACE);
    let _ = stderr_pipe.done.recv_timeout(PIPE_JOIN_GRACE);
    Ok(status)
}

fn map_exit_status(status: ExitStatus) -> OracleExitStatus {
    status.code().map_or_else(
        || {
            #[cfg(unix)]
            let signal = status
                .signal()
                .and_then(|value| u32::try_from(value).ok())
                .and_then(NonZeroU32::new);
            #[cfg(not(unix))]
            let signal = None;
            OracleExitStatus::Signaled { signal }
        },
        |code| OracleExitStatus::Exited { code },
    )
}

#[cfg(test)]
mod tests {
    use std::fs;

    use pretty_assertions::assert_eq;
    use tempfile::TempDir;

    use super::*;
    use crate::model::OracleKind;
    use crate::verify::parsers::parse_oracle_counts;

    #[test]
    fn timeout_kills_grandchild_and_preserves_prior_output() {
        let temp = TempDir::new().unwrap();
        let pid_file = temp.path().join("grandchild.pid");
        let script = format!(
            "printf 'before-timeout\\n'; (trap '' TERM; echo $$ > '{}'; sleep 30) & wait",
            pid_file.display()
        );
        let command = OracleCommand {
            name: String::from("hang"),
            program: String::from("sh"),
            args: vec![String::from("-c"), script],
            kind: OracleKind::ExitCode,
        };
        let result = run_oracle_command(&command, temp.path(), Duration::from_millis(200)).unwrap();
        let grandchild_pid = fs::read_to_string(&pid_file).unwrap().trim().to_owned();
        let alive = Command::new("kill")
            .args(["-0", &grandchild_pid])
            .status()
            .unwrap()
            .success();

        assert_eq!(result.status, OracleExitStatus::TimedOut);
        assert!(result.stdout.contains("before-timeout"));
        assert!(
            !alive,
            "grandchild PID {grandchild_pid} leaked after timeout"
        );
    }

    #[test]
    fn normal_exit_with_lingering_pipe_descendant_does_not_hang() {
        let temp = TempDir::new().unwrap();
        let command = OracleCommand {
            name: String::from("leak"),
            program: String::from("sh"),
            args: vec![
                String::from("-c"),
                String::from("printf 'done\\n'; (sleep 30) & exit 0"),
            ],
            kind: OracleKind::ExitCode,
        };
        let started = Instant::now();
        let result = run_oracle_command(&command, temp.path(), Duration::from_secs(5)).unwrap();
        assert_eq!(result.status, OracleExitStatus::Exited { code: 0 });
        assert!(result.stdout.contains("done"));
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn pipe_capture_caps_output_within_budget_and_preserves_trailing_summary() {
        let temp = TempDir::new().unwrap();
        let command = OracleCommand {
            name: String::from("noisy"),
            program: String::from("sh"),
            args: vec![
                String::from("-c"),
                String::from(
                    "head -c 1400000 /dev/zero | tr '\\0' 'x'; printf '\\ntest result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\\n'",
                ),
            ],
            kind: OracleKind::RustTest,
        };
        let result = run_oracle_command(&command, temp.path(), Duration::from_secs(10)).unwrap();
        let counts =
            parse_oracle_counts(OracleKind::RustTest, &result.stdout, &result.stderr).unwrap();
        assert!(result.truncated);
        assert!(result.stdout.starts_with(TRUNCATED_PREFIX));
        assert!(result.stdout.len() <= MAX_ORACLE_OUTPUT_BYTES);
        assert_eq!(counts.passed_count(true), 7);
    }

    #[test]
    fn rolling_tail_bounds_invalid_utf8_and_preserves_trailing_content() {
        let mut untruncated_bad = RollingTail::default();
        untruncated_bad.push(&vec![0xff; MAX_TAIL_PAYLOAD_BYTES]);
        let rendered_untrunc = untruncated_bad.render();

        let mut truncated_mixed = RollingTail::default();
        let mut mixed = vec![0xff; 600_000];
        mixed.extend(std::iter::repeat_n(b'a', 600_000));
        mixed.extend_from_slice(b"TAIL_MARKER");
        truncated_mixed.push(&mixed);
        let rendered_mixed = truncated_mixed.render();

        assert!(rendered_untrunc.truncated);
        assert!(rendered_untrunc.text.len() <= MAX_ORACLE_OUTPUT_BYTES);
        assert!(rendered_mixed.text.len() <= MAX_ORACLE_OUTPUT_BYTES);
        assert!(rendered_mixed.text.ends_with("TAIL_MARKER"));
    }

    #[test]
    fn rolling_tail_keeps_single_long_line_ending_with_newline() {
        let mut tail = RollingTail::default();
        let mut payload = vec![b'z'; MAX_ORACLE_OUTPUT_BYTES];
        payload.push(b'\n');
        tail.push(&payload);
        let rendered = tail.render();
        assert!(rendered.truncated);
        assert!(rendered.text.len() > TRUNCATED_PREFIX.len() + 1_000);
        assert!(rendered.text.ends_with("z\n"));
    }
}
