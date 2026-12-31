// Copyright (C) 2026 yosana
// SPDX-License-Identifier: GPL-3.0-or-later

// crates/image/src/pipeline.rs

use std::ffi::OsString;
use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use crate::core::constants::{PIPELINE_CHUNK_BYTES, PIPELINE_STDERR_CAP_BYTES};

/// Why a filter run failed. Every variant is recoverable: nothing in this
/// module panics, so a bad image or a dying child can never take a resident
/// daemon (`panic = "abort"`) down with it.
#[derive(Debug)]
pub enum PipelineError {
    /// The child could not be started (binary missing, not executable, ...).
    Spawn(io::Error),
    /// Reading the caller's input stream failed.
    Source(io::Error),
    /// Writing to the caller's output stream failed.
    Sink(io::Error),
    /// I/O with the child's pipes, or waiting on it, failed.
    Child(io::Error),
    /// The child ran but exited unsuccessfully (non-zero code, or killed by
    /// a signal when `code` is `None`). `stderr` is a capped excerpt.
    Failed { code: Option<i32>, stderr: String },
    /// The child outlived its wall-clock budget and was killed (together
    /// with any processes it had spawned). Carries the budget that was exceeded.
    Timeout(Duration),
    /// The isolated environment the child must run in (a private scratch
    /// directory) could not be prepared, so nothing was started. Like
    /// `Spawn` this says nothing about the data or the tool's health.
    Isolation(io::Error),
}

impl PipelineError {
    /// True when the tool itself could not be spawned (absent, wrong architecture,
    /// invalid binary format, permission denied, or OS spawn failure) — the caller's
    /// cue to fall back to raw persistence rather than treating it as input rejection.
    pub fn is_unavailable(&self) -> bool {
        matches!(self, Self::Spawn(_))
    }
}

impl fmt::Display for PipelineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "failed to start external process: {e}"),
            Self::Source(e) => write!(f, "failed to read pipeline input: {e}"),
            Self::Sink(e) => write!(f, "failed to write pipeline output: {e}"),
            Self::Child(e) => write!(f, "pipe I/O with external process failed: {e}"),
            Self::Failed { code: Some(code), stderr } => write!(f, "external process exited with status {code}: {stderr}"),
            Self::Failed { code: None, stderr } => write!(f, "external process was terminated by a signal: {stderr}"),
            Self::Timeout(limit) => write!(f, "external process exceeded its {}s time limit and was killed", limit.as_secs_f64()),
            Self::Isolation(e) => write!(f, "failed to prepare an isolated environment for the external process: {e}"),
        }
    }
}

impl std::error::Error for PipelineError {}

/// The complete environment a child runs with. Applying it first discards
/// every inherited variable, then sets exactly the listed ones, so nothing in
/// the daemon's own environment (`MAGICK_CONFIGURE_PATH`, `LD_PRELOAD`,
/// `HOME`, ...) can steer how the child loads configuration or code.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChildEnv {
    vars: Vec<(OsString, OsString)>,
}

impl ChildEnv {
    /// An empty environment: the child sees no variables at all.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds (or replaces) one variable.
    pub fn set(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        let (key, value) = (key.into(), value.into());
        self.vars.retain(|(existing, _)| *existing != key);
        self.vars.push((key, value));
        self
    }

    pub fn vars(&self) -> &[(OsString, OsString)] {
        &self.vars
    }

    /// Replaces `command`'s environment with this one.
    pub fn apply(&self, command: &mut Command) {
        command.env_clear();
        command.envs(self.vars.iter().map(|(key, value)| (key, value)));
    }
}

/// Byte counts of a completed run. `bytes_in` counts what the child
/// accepted on stdin, which is less than the input's length if the child
/// stopped reading early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transfer {
    pub bytes_in: u64,
    pub bytes_out: u64,
}

enum FeedFailure {
    Source(io::Error),
    Child(io::Error),
}

enum RelayFailure {
    Sink(io::Error),
    Child(io::Error),
}

/// Copies `source` into the child's stdin, then drops it so the child sees EOF.
///
/// A `BrokenPipe` on the write is not an error here: it means the child
/// stopped reading (it finished, or rejected the input and exited), and the
/// exit status — inspected by the caller — is the authoritative verdict.
fn feed<R: Read, W: Write>(mut source: R, mut stdin: W) -> Result<u64, FeedFailure> {
    let mut chunk = vec![0u8; PIPELINE_CHUNK_BYTES];
    let mut total = 0u64;
    loop {
        let n = match source.read(&mut chunk) {
            Ok(0) => return Ok(total),
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(FeedFailure::Source(e)),
        };
        match stdin.write_all(&chunk[..n]) {
            Ok(()) => total += n as u64,
            Err(e) if e.kind() == ErrorKind::BrokenPipe => return Ok(total),
            Err(e) => return Err(FeedFailure::Child(e)),
        }
    }
}

/// Copies the child's stdout into the caller's sink, then flushes it.
fn relay<R: Read, W: Write>(mut from: R, to: &mut W) -> Result<u64, RelayFailure> {
    let mut chunk = vec![0u8; PIPELINE_CHUNK_BYTES];
    let mut total = 0u64;
    loop {
        let n = match from.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(RelayFailure::Child(e)),
        };
        to.write_all(&chunk[..n]).map_err(RelayFailure::Sink)?;
        total += n as u64;
    }
    to.flush().map_err(RelayFailure::Sink)?;
    Ok(total)
}

/// Reads `from` to EOF but keeps only the first `cap` bytes. Draining to EOF
/// is the point: a child that fills the stderr pipe while nobody reads it
/// blocks forever, which would stall the whole pipeline.
fn drain_capped<R: Read>(mut from: R, cap: usize) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match from.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let room = cap.saturating_sub(kept.len());
                kept.extend_from_slice(&chunk[..n.min(room)]);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    kept
}

/// SIGKILLs the child's whole process group. The child is started as the
/// leader of its own group (`process_group(0)`, so its pgid is its pid),
/// which makes this reach any helper processes it spawned too. That matters
/// beyond tidiness: a surviving grandchild would keep the stdout/stderr
/// pipes open, so the reader threads would never see EOF and the pipeline
/// would still hang after the "kill".
///
/// Callers must only use this while the child has not been reaped (see
/// `Watchdog`): until then the pid is reserved by the kernel and cannot name
/// an unrelated process.
fn kill_process_group(pid: u32) {
    let Ok(pgid) = i32::try_from(pid) else { return };
    // SAFETY: `kill(2)` takes plain integers and has no memory-safety
    // preconditions; a negative pid addresses the process group `pgid`.
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
}

/// Blocks until the child has exited, *without* reaping it. The zombie keeps
/// its pid reserved, so a watchdog that is still about to signal that pid
/// cannot hit a recycled one; the actual reap (`Child::wait`) happens only
/// after the watchdog has been told to stand down.
fn wait_exit_without_reaping(pid: u32) {
    // SAFETY: an all-zero `siginfo_t` is a valid value for `waitid` to
    // overwrite; it is only ever written to, never read.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: `info` is a valid, exclusive out-parameter for the call,
        // and `P_PID` with a pid we spawned and have not yet reaped is valid.
        let rc = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT) };
        if rc == 0 || io::Error::last_os_error().kind() != ErrorKind::Interrupted {
            return;
        }
    }
}

/// Best-effort termination plus reaping, so an abandoned child never lingers
/// as a zombie or keeps a pipe end open.
fn reap(child: &mut Child) {
    kill_process_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WatchState {
    Running,
    /// The child exited on its own (or was killed for another reason) and
    /// the watchdog must not signal anything any more.
    Finished,
    /// The deadline passed and the watchdog killed the child's group.
    TimedOut,
}

/// Wall-clock deadline for one child. The state lives under a mutex so that
/// "deadline passed, kill" and "child finished, stand down" are mutually
/// exclusive: the kill only ever happens while the state is `Running`, and
/// the main thread flips it to `Finished` *before* reaping. Combined with
/// `wait_exit_without_reaping`, the pid is guaranteed to still belong to our
/// (possibly zombie) child whenever a kill is sent.
struct Watchdog {
    state: Mutex<WatchState>,
    wake: Condvar,
}

impl Watchdog {
    fn new() -> Self {
        Self { state: Mutex::new(WatchState::Running), wake: Condvar::new() }
    }

    fn lock(&self) -> MutexGuard<'_, WatchState> {
        // A poisoned lock only means another thread panicked; the plain-enum
        // state inside is still valid, so carry on rather than propagate.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Body of the watchdog thread: sleeps until the deadline or until told
    /// to stand down, and kills the process group only in the former case.
    fn supervise(&self, pid: u32, timeout: Duration) {
        let (mut state, _) = self
            .wake
            .wait_timeout_while(self.lock(), timeout, |s| *s == WatchState::Running)
            .unwrap_or_else(PoisonError::into_inner);
        if *state == WatchState::Running {
            kill_process_group(pid);
            *state = WatchState::TimedOut;
        }
    }

    /// Stands the watchdog down. Returns whether it had already fired.
    fn finish(&self) -> bool {
        let mut state = self.lock();
        if *state == WatchState::Running {
            *state = WatchState::Finished;
        }
        let timed_out = *state == WatchState::TimedOut;
        drop(state);
        self.wake.notify_all();
        timed_out
    }
}

fn join_worker<T>(handle: thread::ScopedJoinHandle<'_, T>) -> Result<T, PipelineError> {
    handle
        .join()
        .map_err(|_| PipelineError::Child(io::Error::other("pipeline worker thread panicked")))
}

/// Runs `program args...` as a filter: `input` is streamed into its stdin
/// and its stdout is streamed into `output`, neither side ever buffered
/// whole in memory (at most one `PIPELINE_CHUNK_BYTES` chunk per direction).
///
/// # Deadlock freedom
///
/// A pipe holds roughly 64KiB. If the parent wrote all of `input` before
/// reading any output, a filter that emits output while it is still
/// consuming input would fill its stdout pipe and block; the parent would
/// in turn block on the full stdin pipe, and neither could ever proceed.
/// To rule that out structurally, three activities always run concurrently:
///
/// 1. a scoped worker feeds `input` into the child's stdin,
/// 2. a scoped worker drains the child's stderr (capped excerpt kept),
/// 3. the calling thread relays the child's stdout into `output`.
///
/// Each pipe therefore always has a live peer, whatever order the child
/// reads and writes in. The chunk buffers are the price of the `Read`/`Write`
/// boundary; the memory road never hands descriptors to the child.
///
/// # Failure semantics
///
/// On `Err`, `output` may already hold partial bytes and must be discarded.
/// When several things go wrong at once, the most causal one is reported:
/// sink and source failures (the caller's own streams), then child pipe
/// failures, then the child's exit status. If the sink fails the child is
/// killed, because nobody will read its output any more.
pub fn run_filter<R, W>(program: &str, args: &[&str], input: R, output: &mut W) -> Result<Transfer, PipelineError>
where
    R: Read + Send,
    W: Write,
{
    run_filter_to_writer(program, args, None, input, output, None)
}

/// [`run_filter`] with a wall-clock budget. If the child (or anything it
/// spawned) is still running `timeout` after the start, its whole process
/// group is SIGKILLed: every pipe closes, all three workers unblock, the
/// child is reaped, and the run ends with [`PipelineError::Timeout`] —
/// taking precedence over the secondary symptoms of the kill (a signal exit
/// status, broken pipes). A run that finishes in time is unaffected, and its
/// watchdog thread is released immediately rather than sleeping out the
/// remaining budget. As with every error, `output` may be partial.
pub fn run_filter_timeout<R, W>(
    program: &str,
    args: &[&str],
    input: R,
    output: &mut W,
    timeout: Duration,
) -> Result<Transfer, PipelineError>
where
    R: Read + Send,
    W: Write,
{
    run_filter_to_writer(program, args, None, input, output, Some(timeout))
}

/// [`run_filter`] / [`run_filter_timeout`] in a controlled environment: the
/// child gets exactly `env` and nothing inherited (a `timeout` of `None`
/// means no deadline). Everything else, including the failure semantics,
/// is identical.
pub fn run_filter_in_env<R, W>(
    program: &str,
    args: &[&str],
    env: &ChildEnv,
    input: R,
    output: &mut W,
    timeout: Option<Duration>,
) -> Result<Transfer, PipelineError>
where
    R: Read + Send,
    W: Write,
{
    run_filter_to_writer(program, args, Some(env), input, output, timeout)
}

/// [`run_filter_in_env`]'s engine for a caller-supplied sink: the child's
/// stdout is relayed through a chunk buffer into `output`.
fn run_filter_to_writer<R, W>(
    program: &str,
    args: &[&str],
    env: Option<&ChildEnv>,
    input: R,
    output: &mut W,
    timeout: Option<Duration>,
) -> Result<Transfer, PipelineError>
where
    R: Read + Send,
    W: Write,
{
    run_filter_inner(program, args, env, input, |stdout| relay(stdout, output), timeout)
        .map(|(bytes_in, bytes_out)| Transfer { bytes_in, bytes_out })
}

/// The one implementation behind every `run_filter*`: spawns the child, feeds
/// its stdin from a thread, lets `drain` consume its stdout on the calling
/// thread, and returns `(bytes_in, drained)`.
fn run_filter_inner<R, T, D>(
    program: &str,
    args: &[&str],
    env: Option<&ChildEnv>,
    input: R,
    drain: D,
    timeout: Option<Duration>,
) -> Result<(u64, T), PipelineError>
where
    R: Read + Send,
    D: FnOnce(&mut ChildStdout) -> Result<T, RelayFailure>,
{
    let mut command = Command::new(program);
    command.args(args);
    if let Some(env) = env {
        env.apply(&mut command);
    }
    let spawned = command
        // Own process group, so a kill can reach the whole process tree.
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    drop(command);
    let mut child = spawned.map_err(PipelineError::Spawn)?;

    let (Some(mut stdout), Some(stderr), Some(child_stdin)) =
        (child.stdout.take(), child.stderr.take(), child.stdin.take())
    else {
        reap(&mut child);
        return Err(PipelineError::Child(io::Error::other("child pipe handle missing")));
    };
    // Best effort, before any byte moves: a 1 MiB pipe lets the child (or the
    // feeder) run ahead of this thread instead of sleeping every 64 KiB.
    let _ = crate::core::pipe::grow(&stdout);
    let _ = crate::core::pipe::grow(&child_stdin);

    // Declared before the scope so the watchdog thread may borrow them.
    let pid = child.id();
    let watchdog = Watchdog::new();

    thread::scope(|scope| {
        // `Builder::spawn_scoped` instead of `Scope::spawn`: the latter
        // panics when the OS refuses a thread, which this module must not do.
        let feeder = match thread::Builder::new().name("y4p-pipe-stdin".into()).spawn_scoped(scope, move || feed(input, child_stdin)) {
            Ok(handle) => handle,
            Err(e) => {
                reap(&mut child);
                return Err(PipelineError::Child(e));
            }
        };
        let drainer = match thread::Builder::new()
            .name("y4p-pipe-stderr".into())
            .spawn_scoped(scope, move || drain_capped(stderr, PIPELINE_STDERR_CAP_BYTES))
        {
            Ok(handle) => handle,
            Err(e) => {
                // Killing the child breaks the feeder's pipe, so the scope's
                // implicit join cannot hang on it.
                reap(&mut child);
                return Err(PipelineError::Child(e));
            }
        };

        let watchdog = &watchdog;
        let watcher = match timeout {
            None => None,
            Some(limit) => {
                let spawned = thread::Builder::new()
                    .name("y4p-pipe-watchdog".into())
                    .spawn_scoped(scope, move || watchdog.supervise(pid, limit));
                match spawned {
                    Ok(handle) => Some(handle),
                    Err(e) => {
                        reap(&mut child);
                        return Err(PipelineError::Child(e));
                    }
                }
            }
        };

        let relayed = drain(&mut stdout);
        if relayed.is_err() {
            kill_process_group(pid);
        }
        if watcher.is_some() {
            // Wait for the exit without reaping so the pid stays reserved,
            // but keep the watchdog armed while the feeder and drainer are
            // joined: a helper process may still hold stdin or stderr open
            // after the child itself has exited, and only the armed watchdog
            // can kill its process group on timeout.
            wait_exit_without_reaping(pid);
        }
        let fed = join_worker(feeder);
        let captured = join_worker(drainer);
        let timed_out = if watcher.is_some() {
            // Stand the watchdog down before reaping so a late kill can
            // never hit a recycled pid (see `Watchdog`).
            watchdog.finish()
        } else {
            false
        };
        let status = child.wait();
        if let Some(handle) = watcher {
            let _ = join_worker(handle);
        }

        if timed_out {
            return Err(PipelineError::Timeout(timeout.unwrap_or_default()));
        }

        let drained = match relayed {
            Ok(drained) => drained,
            Err(RelayFailure::Sink(e)) => return Err(PipelineError::Sink(e)),
            Err(RelayFailure::Child(e)) => return Err(PipelineError::Child(e)),
        };
        let bytes_in = match fed? {
            Ok(n) => n,
            Err(FeedFailure::Source(e)) => return Err(PipelineError::Source(e)),
            Err(FeedFailure::Child(e)) => return Err(PipelineError::Child(e)),
        };
        let status = status.map_err(PipelineError::Child)?;
        if !status.success() {
            let stderr = String::from_utf8_lossy(&captured?).trim().to_owned();
            return Err(PipelineError::Failed { code: status.code(), stderr });
        }
        Ok((bytes_in, drained))
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::mpsc;
    use std::time::Duration;

    /// Deterministic, non-repeating-looking payload so any reordering,
    /// truncation or duplication shows up as an inequality.
    fn patterned(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i.wrapping_mul(31).wrapping_add(i >> 8)) as u8).collect()
    }

    /// Runs `f` on a helper thread and fails the test, rather than hanging
    /// the whole suite, if it has not finished in time — a regression back
    /// to a write-all-then-read design would deadlock, not fail an assert.
    fn within_deadline<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(30))
            .expect("pipeline deadlocked: no completion within 30s")
    }

    fn run_sh(script: &'static str, input: Vec<u8>) -> (Result<Transfer, PipelineError>, Vec<u8>) {
        within_deadline(move || {
            let mut out = Vec::new();
            let result = run_filter("sh", &["-c", script], Cursor::new(input), &mut out);
            (result, out)
        })
    }

    #[test]
    fn small_block_echo_of_256kib_does_not_deadlock() {
        // 256KiB is 4x the 64KiB pipe capacity in each direction. `dd
        // bs=1024` echoes in 1KiB pieces, so it can buffer almost nothing
        // itself: a parent that wrote all input before reading any output
        // would block on a full stdin pipe while dd blocks on a full stdout
        // pipe, forever. (`cat` is deliberately not used here: its own
        // 128KiB buffer hides this deadlock at 256KiB.)
        let payload = patterned(256 * 1024);
        let expected = payload.clone();
        let (result, out) = within_deadline(move || {
            let mut out = Vec::new();
            let result = run_filter("dd", &["bs=1024"], Cursor::new(payload), &mut out);
            (result, out)
        });
        let transfer = result.unwrap();
        assert_eq!(out, expected);
        assert_eq!(transfer, Transfer { bytes_in: 256 * 1024, bytes_out: 256 * 1024 });
    }

    #[test]
    fn multi_megabyte_payload_round_trips_intact() {
        // Well past what pipes plus `cat`'s own buffer can absorb (~256KiB),
        // so a sequential write-then-read parent deadlocks here too.
        let payload = patterned(8 * 1024 * 1024 + 17);
        let expected = payload.clone();
        let (result, out) = within_deadline(move || {
            let mut out = Vec::new();
            let result = run_filter("cat", &[], Cursor::new(payload), &mut out);
            (result, out)
        });
        result.unwrap();
        assert!(out == expected, "output differs from input");
    }

    #[test]
    fn input_that_is_not_a_multiple_of_the_chunk_size_is_not_truncated() {
        let payload = patterned(PIPELINE_CHUNK_BYTES * 3 + 1);
        let expected = payload.clone();
        let (result, out) = within_deadline(move || {
            let mut out = Vec::new();
            let result = run_filter("cat", &[], Cursor::new(payload), &mut out);
            (result, out)
        });
        result.unwrap();
        assert_eq!(out, expected);
    }

    #[test]
    fn empty_input_completes_with_empty_output() {
        let (result, out) = run_sh("cat", Vec::new());
        assert_eq!(result.unwrap(), Transfer { bytes_in: 0, bytes_out: 0 });
        assert!(out.is_empty());
    }

    #[test]
    fn child_flooding_stdout_and_stderr_before_reading_stdin_does_not_deadlock() {
        // The child emits 300KB on each output pipe *before* touching stdin,
        // while the parent is simultaneously pushing 300KB in: all three
        // pipes overflow at once. Only three-way concurrency survives this.
        let (result, out) = run_sh(
            "head -c 300000 /dev/zero; head -c 300000 /dev/zero >&2; cat >/dev/null",
            patterned(300_000),
        );
        let transfer = result.unwrap();
        assert_eq!(out.len(), 300_000);
        assert_eq!(transfer.bytes_in, 300_000);
        assert_eq!(transfer.bytes_out, 300_000);
    }

    #[test]
    fn early_exit_with_unread_large_input_reports_failure_not_a_hang() {
        // The child never reads stdin and exits at once; the parent's
        // 4MiB write hits a broken pipe, which must not be mistaken for the
        // verdict — the exit status is.
        let (result, _) = run_sh("echo rejected >&2; exit 3", patterned(4 * 1024 * 1024));
        match result {
            Err(PipelineError::Failed { code, stderr }) => {
                assert_eq!(code, Some(3));
                assert_eq!(stderr, "rejected");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn child_killed_by_a_signal_is_reported_with_no_exit_code() {
        let (result, _) = run_sh("kill -9 $$", Vec::new());
        assert!(matches!(result, Err(PipelineError::Failed { code: None, .. })));
    }

    #[test]
    fn retained_stderr_is_capped_but_fully_drained() {
        // 1MiB of stderr: far past both the pipe buffer and the retained cap.
        let (result, _) = run_sh("head -c 1048576 /dev/zero | tr '\\0' 'e' >&2; exit 1", Vec::new());
        match result {
            Err(PipelineError::Failed { stderr, .. }) => assert_eq!(stderr.len(), PIPELINE_STDERR_CAP_BYTES),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn missing_program_is_classified_as_unavailable() {
        let mut out = Vec::new();
        let err = run_filter("y4p-definitely-not-a-real-binary", &[], Cursor::new(Vec::new()), &mut out)
            .unwrap_err();
        assert!(matches!(err, PipelineError::Spawn(_)));
        assert!(err.is_unavailable());
    }

    #[test]
    fn rejected_input_is_not_classified_as_unavailable() {
        let (result, _) = run_sh("exit 1", Vec::new());
        assert!(!result.unwrap_err().is_unavailable());
    }

    /// Sink that accepts `limit` bytes and then fails, like a closed socket.
    struct FailingSink {
        limit: usize,
        written: usize,
    }

    impl Write for FailingSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.written >= self.limit {
                return Err(io::Error::new(ErrorKind::BrokenPipe, "sink closed"));
            }
            self.written += buf.len();
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn failing_sink_stops_the_child_and_reports_a_sink_error() {
        // `yes` would write forever; the run can only end because the sink
        // failure makes the pipeline kill the child.
        let result = within_deadline(|| {
            let mut sink = FailingSink { limit: 100_000, written: 0 };
            run_filter("yes", &[], Cursor::new(Vec::new()), &mut sink)
        });
        assert!(matches!(result, Err(PipelineError::Sink(_))));
    }

    /// Source that yields `good` bytes and then fails, like a dropped file.
    struct FailingSource {
        good: usize,
    }

    impl Read for FailingSource {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.good == 0 {
                return Err(io::Error::other("source went away"));
            }
            let n = buf.len().min(self.good);
            buf[..n].fill(b'x');
            self.good -= n;
            Ok(n)
        }
    }

    #[test]
    fn failing_source_is_reported_as_a_source_error() {
        let result = within_deadline(|| {
            let mut out = Vec::new();
            run_filter("cat", &[], FailingSource { good: 200_000 }, &mut out)
        });
        assert!(matches!(result, Err(PipelineError::Source(_))));
    }

    #[test]
    fn feed_treats_broken_pipe_as_a_clean_stop() {
        struct ClosedPipe;
        impl Write for ClosedPipe {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::from(ErrorKind::BrokenPipe))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let fed = feed(Cursor::new(patterned(1000)), ClosedPipe);
        assert!(matches!(fed, Ok(0)));
    }

    #[test]
    fn drain_capped_keeps_only_the_prefix() {
        let kept = drain_capped(Cursor::new(patterned(10_000)), 100);
        assert_eq!(kept, patterned(100));
    }

    #[test]
    fn display_distinguishes_exit_codes_from_signals() {
        let coded = PipelineError::Failed { code: Some(2), stderr: "bad".into() }.to_string();
        let signalled = PipelineError::Failed { code: None, stderr: "bad".into() }.to_string();
        assert!(coded.contains("status 2"));
        assert!(signalled.contains("signal"));
    }

    #[test]
    fn is_unavailable_returns_true_for_all_spawn_error_kinds() {
        assert!(PipelineError::Spawn(io::Error::new(io::ErrorKind::NotFound, "not found")).is_unavailable());
        assert!(PipelineError::Spawn(io::Error::new(io::ErrorKind::PermissionDenied, "denied")).is_unavailable());
        assert!(PipelineError::Spawn(io::Error::new(io::ErrorKind::InvalidData, "exec format error")).is_unavailable());
        assert!(PipelineError::Spawn(io::Error::other("dynamic linker fault")).is_unavailable());

        // Non-spawn failures must NOT be reported as unavailable
        assert!(!PipelineError::Source(io::Error::other("read error")).is_unavailable());
        assert!(!PipelineError::Sink(io::Error::other("write error")).is_unavailable());
        assert!(!PipelineError::Child(io::Error::other("pipe broken")).is_unavailable());
        assert!(!PipelineError::Failed { code: Some(1), stderr: "syntax error".into() }.is_unavailable());
    }

    // --- wall-clock timeout ---

    fn run_sh_timeout(
        script: &'static str,
        input: Vec<u8>,
        timeout: Duration,
    ) -> (Result<Transfer, PipelineError>, Vec<u8>, Duration) {
        within_deadline(move || {
            let started = std::time::Instant::now();
            let mut out = Vec::new();
            let result = run_filter_timeout("sh", &["-c", script], Cursor::new(input), &mut out, timeout);
            (result, out, started.elapsed())
        })
    }

    /// True once `pid` is no longer actively executing (either completely reaped,
    /// or in state 'Z' waiting for PID 1 / init to reap it).
    fn process_is_gone(pid: u32) -> bool {
        let Ok(p) = i32::try_from(pid) else { return true };
        // SAFETY: signal 0 performs error checking without delivering a signal.
        let exists = unsafe { libc::kill(p, 0) == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) };
        if !exists {
            return true;
        }

        // Process entry still present in kernel table: check if it has transitioned to
        // Zombie ('Z') state, meaning SIGKILL successfully terminated its execution.
        match std::fs::read_to_string(format!("/proc/{pid}/status")) {
            Err(_) => true,
            Ok(status) => status.lines().any(|l| l.starts_with("State:") && l.contains('Z')),
        }
    }

    fn wait_until_gone(pid: u32) -> bool {
        // Allow up to 5 seconds (100 * 50ms) to accommodate heavy CI runner load.
        for _ in 0..100 {
            if process_is_gone(pid) {
                return true;
            }
            thread::sleep(Duration::from_millis(50));
        }
        false
    }

    #[test]
    fn a_hanging_child_is_killed_at_the_deadline_with_a_timeout_error() {
        let limit = Duration::from_millis(300);
        let (result, _, elapsed) = run_sh_timeout("sleep 30; echo unreachable", Vec::new(), limit);
        match result {
            Err(PipelineError::Timeout(reported)) => assert_eq!(reported, limit),
            other => panic!("expected Timeout, got {other:?}"),
        }
        assert!(elapsed >= limit, "must not fire early: {elapsed:?}");
        assert!(elapsed < Duration::from_secs(10), "must not wait out the child: {elapsed:?}");
    }

    #[test]
    fn a_hung_child_that_never_reads_a_large_input_is_still_unblocked() {
        // 4MiB can never fit in the pipe: the stdin feeder is blocked in
        // write(2) until the kill breaks the pipe.
        let (result, _, elapsed) = run_sh_timeout("sleep 30", patterned(4 * 1024 * 1024), Duration::from_millis(300));
        assert!(matches!(result, Err(PipelineError::Timeout(_))), "got {result:?}");
        assert!(elapsed < Duration::from_secs(10));
    }

    #[test]
    fn a_child_that_closes_stdout_and_then_hangs_is_still_killed() {
        // The relay sees EOF at once; only the wait for exit can hang.
        let (result, _, elapsed) = run_sh_timeout("exec >&-; sleep 30", Vec::new(), Duration::from_millis(300));
        assert!(matches!(result, Err(PipelineError::Timeout(_))), "got {result:?}");
        assert!(elapsed < Duration::from_secs(10));
    }

    #[test]
    fn a_helper_holding_stderr_open_after_child_exit_is_still_killed() {
        // The child exits and closes stdout, so the relay sees EOF and the
        // child becomes waitable; the background helper keeps stderr open,
        // so the drainer cannot finish until the armed watchdog kills the
        // process group.
        let (result, _, elapsed) = run_sh_timeout("sleep 60 >&2 & exit 0", Vec::new(), Duration::from_millis(300));
        assert!(matches!(result, Err(PipelineError::Timeout(_))), "got {result:?}");
        assert!(elapsed < Duration::from_secs(10));
    }

    #[test]
    fn the_killed_child_is_reaped_rather_than_left_as_a_zombie() {
        let (result, out, _) = run_sh_timeout("echo $$; sleep 30; echo x", Vec::new(), Duration::from_millis(400));
        assert!(matches!(result, Err(PipelineError::Timeout(_))));
        let pid: u32 = String::from_utf8_lossy(&out).trim().parse().unwrap();
        // A zombie would still have a /proc entry (state Z); a reaped
        // child has none at all.
        assert!(
            std::fs::metadata(format!("/proc/{pid}")).is_err(),
            "pid {pid} was killed but not reaped"
        );
    }

    #[test]
    fn helper_processes_spawned_by_the_child_are_killed_too() {
        // The grandchild inherits the stdout pipe. If only the direct child
        // were killed, the pipe would stay open and the run would hang.
        let (result, out, elapsed) = run_sh_timeout("sleep 60 & echo $!; wait", Vec::new(), Duration::from_millis(500));
        assert!(matches!(result, Err(PipelineError::Timeout(_))), "got {result:?}");
        assert!(elapsed < Duration::from_secs(10));
        let grandchild: u32 = String::from_utf8_lossy(&out).trim().parse().unwrap();
        assert!(wait_until_gone(grandchild), "grandchild {grandchild} survived the group kill");
    }

    #[test]
    fn a_child_that_finishes_in_time_is_unaffected_and_the_watchdog_is_released_promptly() {
        // A 60s budget the run must not sit out.
        let payload = patterned(256 * 1024);
        let expected = payload.clone();
        let (result, elapsed, out) = within_deadline(move || {
            let started = std::time::Instant::now();
            let mut out = Vec::new();
            let result = run_filter_timeout("cat", &[], Cursor::new(payload), &mut out, Duration::from_secs(60));
            (result, started.elapsed(), out)
        });
        result.unwrap();
        assert_eq!(out, expected);
        assert!(elapsed < Duration::from_secs(10), "the watchdog thread kept the run waiting: {elapsed:?}");
    }

    #[test]
    fn ordinary_failures_are_not_mistaken_for_timeouts() {
        let (result, _, _) = run_sh_timeout("echo nope >&2; exit 3", Vec::new(), Duration::from_secs(30));
        match result {
            Err(PipelineError::Failed { code, stderr }) => {
                assert_eq!(code, Some(3));
                assert_eq!(stderr, "nope");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn a_zero_budget_times_out_immediately_instead_of_hanging() {
        let (result, _, elapsed) = run_sh_timeout("sleep 30", Vec::new(), Duration::ZERO);
        assert!(matches!(result, Err(PipelineError::Timeout(_))), "got {result:?}");
        assert!(elapsed < Duration::from_secs(10));
    }

    #[test]
    fn a_failing_sink_is_still_reported_as_a_sink_error_under_a_timeout() {
        let result = within_deadline(|| {
            let mut sink = FailingSink { limit: 100_000, written: 0 };
            run_filter_timeout("yes", &[], Cursor::new(Vec::new()), &mut sink, Duration::from_secs(60))
        });
        assert!(matches!(result, Err(PipelineError::Sink(_))), "got {result:?}");
    }

    #[test]
    fn many_quick_runs_under_a_deadline_never_race_into_a_false_timeout() {
        // Hammers the finish-versus-fire handshake: every run completes long
        // before its deadline, so any Timeout would be a race bug.
        within_deadline(|| {
            for round in 0..150 {
                let mut out = Vec::new();
                let result = run_filter_timeout("cat", &[], Cursor::new(patterned(1000 + round)), &mut out, Duration::from_secs(20));
                assert!(result.is_ok(), "round {round}: {result:?}");
                assert_eq!(out.len(), 1000 + round);
            }
        });
    }

    #[test]
    fn timeout_display_names_the_limit() {
        let text = PipelineError::Timeout(Duration::from_secs(15)).to_string();
        assert!(text.contains("15") && text.contains("time limit"), "{text}");
        assert!(!PipelineError::Timeout(Duration::from_secs(15)).is_unavailable());
    }

}
