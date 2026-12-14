//! One runner for the external tools (issue #481): the
//! frame extractor (frames.rs), the PDF tools (pdf.rs), and
//! the video encoder (video.rs) start their
//! operator-configured programs through `run_tool`, which
//! holds the whole discipline in one place: no shell, an
//! empty environment, the temporary directory as the
//! working directory, the program's own process group
//! (killed whole at the deadline or the output cap), a
//! capped stdout, a drained stderr, and the kernel limits
//! below. A tool module keeps only its argv, its input, its
//! caps, and how a `ToolError` reads in its own error
//! type.
//!
//! The resource bounds (issue #362): the wall-clock
//! timeouts kill the process group, but the children also
//! run under kernel resource limits, so a tool that
//! allocates without bound or spins on CPU meets a hard
//! stop in the kernel as well: address space is capped at
//! what the calling module sizes for its tool's work (the
//! `max_address_space` of each `ToolCommand`), CPU time
//! is capped just past the most the wall-clock budget
//! allows on this host's cores (the wall clock stays the
//! precise mechanism; the CPU limit is the backstop), and
//! core files are off. The child's OOM score is raised to
//! the maximum as well, as the SVG worker raises its own,
//! so a host that runs short of memory anyway has the
//! kernel end the tool before the server.
//!
//! The limits are applied with `prlimit` right after the
//! spawn: the crate forbids unsafe code, so the
//! `pre_exec` route is closed. A child therefore starts
//! un-limited for the microseconds its loader needs
//! before the parent sets the limits; it cannot do
//! meaningful work of its own in that window, and the
//! wall-clock group kill covers the whole lifetime
//! regardless. `prlimit` is a Linux syscall, and the OOM
//! score a Linux file, so the kernel limits exist only
//! there; on other platforms the wall clock and the group
//! kill are the bounds, as they were before this module.
//!
//! A child that is this binary (the SVG worker, issue
//! #447) caps itself instead, with `limit_self` as it
//! starts: `setrlimit` on oneself has no startup window
//! and works on macOS as well.
//!
//! What the empty environment does and does not do (issue
//! #605): the server's secrets are not passed to a tool, in
//! its argv or its environment. It is not a sandbox. A tool
//! runs as the server's user, so a tool that a hostile
//! source compromises can signal the server and read or
//! write whatever the server can: the presets and source
//! roots files, the C2PA key, the disk result tier. On
//! Linux the server marks itself non-dumpable at startup,
//! which keeps such a tool out of the server's `/proc`
//! files (its environment and memory). A tool whose program
//! the server's user can read is dumpable again once its
//! exec completes; `spawn` can return just before that, so
//! the OOM score write retries for up to 2 ms.
//! SECURITY.md records this.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// What a tool reads on its stdin.
pub(crate) enum ToolInput<'a> {
    /// A file handed over as the tool's stdin, read from
    /// wherever its offset stands: a regular file, which the
    /// tool can seek (the frame extractor's staged source,
    /// issue #411).
    File(File),
    /// Bytes fed through a pipe from a writer thread, so a
    /// tool that reads slowly, or not at all, never blocks
    /// the caller.
    Bytes(&'a [u8]),
    /// A feeder that writes the input itself, on the writer
    /// thread, for input too large to build up front (the
    /// video encoder's frames, each repeated for its
    /// scheduled count). Stdin closes when it returns. A
    /// failed write means the tool stopped reading, and its
    /// exit status and output say why, so the feeder's error
    /// is dropped.
    Writer(Feed),
}

/// The feeder behind [`ToolInput::Writer`].
pub(crate) type Feed = Box<dyn FnOnce(&mut ChildStdin) -> std::io::Result<()> + Send>;

/// Where a tool's stdout goes (issue #786).
pub(crate) enum StdoutSink {
    /// A pipe drained on a reader thread and capped at
    /// `max_stdout` bytes: one byte more kills the process
    /// group and fails the run. The default for every tool
    /// whose output is a byte stream.
    Pipe,
    /// A seekable in-memory file (a memfd on Linux, a private
    /// temporary file elsewhere), read back once the tool has
    /// exited. A tool whose writer seeks its own output cannot
    /// use a pipe: libtiff seeks back to patch the TIFF header,
    /// and on a pipe that seek fails. The sink's size is
    /// bounded by `RLIMIT_FSIZE` at `max_stdout` where that
    /// limit exists (the same places the other kernel caps do),
    /// and by the read-back cap everywhere.
    Seekable,
}

/// One run of an external tool: the program, its argv, its
/// input, and the bounds the run obeys.
pub(crate) struct ToolCommand<'a> {
    /// The program, started directly, never through a shell.
    pub(crate) program: &'a Path,
    /// The argv, built in full by the calling module.
    pub(crate) args: &'a [&'a str],
    /// What the tool reads on stdin.
    pub(crate) input: ToolInput<'a>,
    /// Where the tool's stdout goes: a pipe, or a seekable
    /// in-memory file for a tool that seeks its own output.
    pub(crate) stdout: StdoutSink,
    /// The most stdout the run accepts: one byte more kills
    /// the process group and fails the run (a piped stdout), or
    /// fails the run when the seekable sink is read back.
    pub(crate) max_stdout: usize,
    /// How much of stderr the run keeps for the caller to
    /// read. The rest is drained, so the tool never blocks
    /// on a full pipe, and dropped.
    pub(crate) max_stderr: usize,
    /// When the process group is killed and the run fails.
    /// A caller that stacks runs (a probe, then the work)
    /// passes all of them one deadline (issue #362).
    pub(crate) deadline: Instant,
    /// The kernel's CPU-time backstop for the child:
    /// [`tool_cpu_limit`] of the tool's timeout.
    pub(crate) cpu_limit: Duration,
    /// The kernel's address-space cap for the child, in
    /// bytes. Each tool module sizes it to the most its tool
    /// needs for work within crabcrop's budgets, so an
    /// allocation past that work fails in the tool.
    pub(crate) max_address_space: u64,
}

/// A run that finished inside its deadline and its stdout
/// cap, whatever its exit status.
#[derive(Debug)]
pub(crate) struct ToolRun {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: Vec<u8>,
    /// The head of stderr, up to `max_stderr` bytes, as
    /// lossy UTF-8.
    pub(crate) stderr: String,
    /// Whether stderr passed `max_stderr` and was cut.
    pub(crate) stderr_truncated: bool,
    /// The end of the whole stderr stream, for
    /// [`ToolRun::stderr_excerpt`].
    stderr_tail: String,
}

/// How many characters of stderr an error message quotes.
const STDERR_EXCERPT_CHARS: usize = 500;

/// How many bytes of stderr's end a run keeps for its
/// excerpt, whatever `max_stderr` keeps of the head: room
/// for the excerpt at four bytes a character, plus a
/// character the cut splits.
const STDERR_TAIL_BYTES: usize = 4 * STDERR_EXCERPT_CHARS + 4;

impl ToolRun {
    /// The end of the tool's stderr, for error text: the
    /// last 500 characters of the whole stream, where a tool
    /// reports its failure, trimmed.
    pub(crate) fn stderr_excerpt(&self) -> String {
        excerpt(&self.stderr_tail)
    }
}

/// The last [`STDERR_EXCERPT_CHARS`] characters of `text`,
/// trimmed, or "no error output" when nothing is left.
fn excerpt(text: &str) -> String {
    let start = text
        .char_indices()
        .rev()
        .nth(STDERR_EXCERPT_CHARS - 1)
        .map_or(0, |(at, _)| at);
    let tail = text[start..].trim();
    if tail.is_empty() {
        "no error output".to_string()
    } else {
        tail.to_string()
    }
}

/// What the stderr drain hands back.
#[derive(Default)]
struct Stderr {
    head: String,
    truncated: bool,
    tail: String,
}

/// What a pipe reader hands back when its pipe closes.
enum Output {
    Stdout(Result<Vec<u8>, ToolError>),
    Stderr(Stderr),
}

#[cfg(test)]
thread_local! {
    /// How long the stdout and stderr readers of a run
    /// started on this thread wait before they hand over
    /// what they read.
    static READER_HOLD: std::cell::Cell<(Duration, Duration)> =
        const { std::cell::Cell::new((Duration::ZERO, Duration::ZERO)) };

    /// How many runs this thread has started, so a test can
    /// count the runs a caller makes: one killed as soon as
    /// it starts leaves nothing else to count it by.
    pub(crate) static RUNS_STARTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Stand in for pipe readers the scheduler starves (issue
/// #566): until the guard drops, the runs this thread
/// starts hand over their stdout `stdout` after its pipe
/// closes, and their stderr `stderr` after its pipe
/// closes. Runs started on other threads, other tests'
/// included, are not held.
#[cfg(test)]
pub(crate) fn hold_readers(stdout: Duration, stderr: Duration) -> ReaderHold {
    READER_HOLD.with(|cell| cell.set((stdout, stderr)));
    ReaderHold
}

/// Ends [`hold_readers`] when dropped.
#[cfg(test)]
#[must_use = "the hold ends when the guard drops"]
pub(crate) struct ReaderHold;

#[cfg(test)]
impl Drop for ReaderHold {
    fn drop(&mut self) {
        READER_HOLD.with(|cell| cell.set((Duration::ZERO, Duration::ZERO)));
    }
}

/// Why a run produced no [`ToolRun`]. Each tool module maps
/// these to its own error type, in its own words.
#[derive(Debug)]
pub(crate) enum ToolError {
    /// The program could not be started.
    Spawn(std::io::Error),
    /// Stdout passed the cap, carried here; the process
    /// group was killed.
    OutputCap(usize),
    /// Reading stdout failed; the process group was killed.
    Read(std::io::Error),
    /// The deadline passed before the tool exited and closed
    /// its stdout and stderr; the process group was killed.
    TimedOut,
    /// Waiting on the program failed.
    Wait(std::io::Error),
}

/// Run a tool once under the standing bounds: the input on
/// stdin, stdout capped at `max_stdout` (past the cap the
/// process group is killed and the run fails), stderr kept
/// up to `max_stderr` while the rest is drained so the tool
/// never blocks on a full pipe, an empty environment, the
/// temporary directory as the working directory, its own
/// process group, the kernel limits, and the deadline. The
/// run ends when the tool has exited and its stdout and
/// stderr have closed. A child the tool leaves holding
/// either open keeps the run going until the deadline,
/// which kills the group and so that child too, unless it
/// left the group.
pub(crate) fn run_tool(command: ToolCommand<'_>) -> Result<ToolRun, ToolError> {
    run_tool_in(command, &std::env::temp_dir())
}

/// [`run_tool`] with the working directory named: the
/// temporary directory, or, in tests, a directory that
/// does not exist.
fn run_tool_in(command: ToolCommand<'_>, work_dir: &Path) -> Result<ToolRun, ToolError> {
    let ToolCommand {
        program,
        args,
        input,
        stdout: stdout_sink,
        max_stdout,
        max_stderr,
        deadline,
        cpu_limit,
        max_address_space,
    } = command;
    let (stdin, feed): (Stdio, Option<Feed>) = match input {
        ToolInput::File(file) => (Stdio::from(file), None),
        ToolInput::Bytes(bytes) => {
            let bytes = bytes.to_vec();
            let feed = move |stdin: &mut ChildStdin| stdin.write_all(&bytes);
            (Stdio::piped(), Some(Box::new(feed)))
        }
        ToolInput::Writer(feed) => (Stdio::piped(), Some(feed)),
    };
    // A seekable stdout is set up before the spawn: the tool
    // writes it directly (no reader thread), and it is read
    // back once the tool exits.
    let seekable = matches!(stdout_sink, StdoutSink::Seekable);
    let mut read_back: Option<File> = None;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(stdin)
        .stderr(Stdio::piped())
        .env_clear();
    if seekable {
        let sink = seekable_stdout().map_err(ToolError::Spawn)?;
        let child_sink = sink.try_clone().map_err(ToolError::Spawn)?;
        cmd.stdout(Stdio::from(child_sink));
        read_back = Some(sink);
    } else {
        cmd.stdout(Stdio::piped());
    }
    // The temporary directory as the working directory gives
    // a tool that writes under a relative path a scratch
    // place, not the server's own directory. It is hygiene,
    // not a bound: when the directory is missing (a TMPDIR
    // naming no directory), the tool runs where the server
    // runs instead of failing every run at spawn with an
    // error that reads like a missing program.
    if work_dir.is_dir() {
        cmd.current_dir(work_dir);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(ToolError::Spawn)?;
    #[cfg(test)]
    RUNS_STARTED.with(|runs| runs.set(runs.get() + 1));
    // A seekable sink is capped with RLIMIT_FSIZE, beside the
    // other kernel caps, so a runaway writer meets a hard stop
    // there as a piped stdout meets the reader's cap.
    limit_child(
        child.id(),
        cpu_limit,
        max_address_space,
        seekable.then_some(max_stdout as u64),
    );

    let writer = feed.map(|feed| {
        let mut stdin_pipe = child.stdin.take().expect("stdin was piped");
        std::thread::spawn(move || {
            let _ = feed(&mut stdin_pipe);
        })
    });

    // One channel for both readers, so the wait below
    // blocks on one receive, whichever reader ends first.
    let (out_tx, out_rx) = mpsc::channel::<Output>();
    let err_tx = out_tx.clone();
    #[cfg(test)]
    let (stdout_hold, stderr_hold) = READER_HOLD.with(std::cell::Cell::get);

    let stdout_thread = if seekable {
        // The seekable sink is read back after the exit; there
        // is no pipe to drain and no stdout sender.
        drop(out_tx);
        None
    } else {
        let mut stdout_pipe = child.stdout.take().expect("stdout was piped");
        Some(std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 64 * 1024];
            let result = loop {
                match stdout_pipe.read(&mut chunk) {
                    Ok(0) => break Ok(buf),
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.len() > max_stdout {
                            break Err(ToolError::OutputCap(max_stdout));
                        }
                    }
                    Err(e) => break Err(ToolError::Read(e)),
                }
            };
            #[cfg(test)]
            std::thread::sleep(stdout_hold);
            let _ = out_tx.send(Output::Stdout(result));
        }))
    };

    let mut stderr_pipe = child.stderr.take().expect("stderr was piped");
    let stderr_thread = std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut truncated = false;
        let mut tail = Vec::new();
        let mut chunk = [0u8; 16 * 1024];
        loop {
            match stderr_pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let take = (max_stderr - kept.len()).min(n);
                    kept.extend_from_slice(&chunk[..take]);
                    truncated |= take < n;
                    tail.extend_from_slice(&chunk[..n]);
                    if tail.len() > 2 * STDERR_TAIL_BYTES {
                        tail.drain(..tail.len() - STDERR_TAIL_BYTES);
                    }
                }
            }
        }
        let tail = &tail[tail.len().saturating_sub(STDERR_TAIL_BYTES)..];
        #[cfg(test)]
        std::thread::sleep(stderr_hold);
        let _ = err_tx.send(Output::Stderr(Stderr {
            head: String::from_utf8_lossy(&kept).into_owned(),
            truncated,
            tail: String::from_utf8_lossy(tail).into_owned(),
        }));
    });

    // The output is whole once both readers reach the end
    // of their pipes, that is, once every process holding
    // them has closed them: the tool and any child it left
    // running. Wait for that until the deadline, not for a
    // fixed grace after the tool's exit: a reader the
    // scheduler held back past such a grace lost its
    // output, and a password-protected PDF then read as no
    // PDF at all (issue #566). The tool is reaped only after
    // this wait. Until then no other process can take its
    // ID, which is also its group's, so the group kill at
    // the deadline reaches a child that holds a pipe after
    // the tool has exited.
    let (mut stdout_from_pipe, mut stderr) = (None, None);
    while stderr.is_none() || (!seekable && stdout_from_pipe.is_none()) {
        match out_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Output::Stdout(Ok(bytes))) => stdout_from_pipe = Some(bytes),
            Ok(Output::Stdout(Err(e))) => {
                kill_tool(&mut child);
                return Err(e);
            }
            Ok(Output::Stderr(report)) => stderr = Some(report),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                kill_tool(&mut child);
                return Err(ToolError::TimedOut);
            }
            // A reader that died without a result: what it
            // had is lost, and the run goes on without it.
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    // Then the exit status, under the same deadline: a tool
    // that closed its output and then hung still gets killed
    // on time. The pipes close as the tool exits, a moment
    // before it can be reaped, so the first naps are short:
    // that moment used to cost most runs a whole 5 ms poll
    // (issue #647).
    let mut nap = Duration::from_micros(50);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_tool(&mut child);
                    return Err(ToolError::TimedOut);
                }
                std::thread::sleep(nap);
                nap = (nap * 2).min(Duration::from_millis(5));
            }
            Err(e) => return Err(ToolError::Wait(e)),
        }
    };
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    // The reader threads are never joined (issue #263): a
    // child that inherited the pipes and holds them open
    // would block a join for its whole lifetime, past the
    // deadline. Their results came through the channel
    // above, which the deadline bounds.
    drop(stdout_thread);
    drop(stderr_thread);
    // A seekable sink is read back now the tool has exited and
    // its writes are whole; a piped stdout came through the
    // channel above.
    let stdout = match read_back {
        Some(sink) => read_seekable(sink, max_stdout)?,
        None => stdout_from_pipe.unwrap_or_default(),
    };
    let stderr = stderr.unwrap_or_default();
    Ok(ToolRun {
        status,
        stdout,
        stderr: stderr.head,
        stderr_truncated: stderr.truncated,
        stderr_tail: stderr.tail,
    })
}

/// Kill a runaway tool and reap it. On Unix the tool leads
/// its own process group, and the whole group takes the
/// signal, so the helpers a wrapper script started die with
/// it (audit R2-31). The direct kill follows: the fallback
/// there, and the whole kill on platforms without process
/// groups. The group kill is the whole mechanism on Unix
/// (issue #272): a descendant that detaches (setsid,
/// double-fork) escapes it by design of the tool contract,
/// which forbids daemonizing.
fn kill_tool(child: &mut Child) {
    #[cfg(unix)]
    {
        if let Ok(pid) = i32::try_from(child.id())
            && let Some(pid) = rustix::process::Pid::from_raw(pid)
        {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// How far past the most CPU time a run can spend inside
/// its wall-clock budget the CPU limit sits (see
/// [`tool_cpu_limit`]).
const TOOL_CPU_GRACE: Duration = Duration::from_secs(5);

/// The CPU-time limit for a tool child whose run has
/// `timeout` of wall clock. The kernel counts CPU time
/// summed over every thread of the process, and FFmpeg
/// decodes and encodes on several, so one wall-clock
/// second can cost as many CPU seconds as the host has
/// usable cores. A limit of the timeout alone killed
/// ordinary multi-threaded extractions long before their
/// wall clock ran out (issue #406), so the limit scales
/// with the cores the child may run on. The wall clock
/// then fires first in every normal shape, and the CPU
/// limit only catches a child the wall clock somehow
/// leaves running.
pub(crate) fn tool_cpu_limit(timeout: Duration) -> Duration {
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    cpu_limit_for(timeout, cores)
}

/// [`tool_cpu_limit`] for a given count of usable cores.
/// One core more than counted: `available_parallelism`
/// rounds a fractional CPU quota down (1.5 CPUs count as
/// one), and a child under that quota can still spend 1.5
/// CPU seconds per wall-clock second.
pub(crate) fn cpu_limit_for(timeout: Duration, cores: usize) -> Duration {
    let cores = u32::try_from(cores).unwrap_or(u32::MAX).saturating_add(1);
    timeout.saturating_mul(cores).saturating_add(TOOL_CPU_GRACE)
}

/// Apply the resource limits to a spawned tool child: the
/// CPU time and address-space caps, no core files (a tool
/// that aborts leaves no core behind per request, as the
/// SVG worker leaves none), and the highest OOM score, so
/// the kernel ends the tool before the server when the
/// host runs short of memory. Raising another process's
/// score needs no privilege when it runs as the same user.
/// Best effort: a limit the platform refuses is skipped
/// (the wall-clock timeout and the process-group kill
/// remain the primary bounds). Linux only: `prlimit` is
/// the one call that sets another process's limits, and
/// it exists nowhere else. Elsewhere this is a no-op, as
/// before.
pub(crate) fn limit_child(
    pid: u32,
    cpu_limit: Duration,
    max_address_space: u64,
    max_file_size: Option<u64>,
) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let Ok(raw) = i32::try_from(pid) else {
            return;
        };
        let Some(pid) = rustix::process::Pid::from_raw(raw) else {
            return;
        };
        let cpu_secs = cpu_limit.as_secs().max(1);
        let _ = rustix::process::prlimit(
            Some(pid),
            rustix::process::Resource::Cpu,
            rustix::process::Rlimit {
                current: Some(cpu_secs),
                maximum: Some(cpu_secs),
            },
        );
        let _ = rustix::process::prlimit(
            Some(pid),
            rustix::process::Resource::As,
            rustix::process::Rlimit {
                current: Some(max_address_space),
                maximum: Some(max_address_space),
            },
        );
        let _ = rustix::process::prlimit(
            Some(pid),
            rustix::process::Resource::Core,
            rustix::process::Rlimit {
                current: Some(0),
                maximum: Some(0),
            },
        );
        // A seekable stdout is bounded here, so a tool that
        // seeks and writes without end (or a file it writes
        // under its working directory) meets a hard stop as a
        // piped stdout meets the reader's cap. Unset for a
        // piped stdout, which the reader caps instead.
        if let Some(bytes) = max_file_size {
            let _ = rustix::process::prlimit(
                Some(pid),
                rustix::process::Resource::Fsize,
                rustix::process::Rlimit {
                    current: Some(bytes),
                    maximum: Some(bytes),
                },
            );
        }
        // `spawn` can return a moment before the child's exec makes
        // it dumpable again (issue #605). Until then its `/proc`
        // files belong to root, and a non-root server's write is
        // refused. The window is well under a millisecond.
        let path = format!("/proc/{raw}/oom_score_adj");
        for _ in 0..20 {
            match std::fs::write(&path, "1000") {
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    std::thread::sleep(Duration::from_micros(100));
                }
                _ => break,
            }
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = (pid, cpu_limit, max_address_space, max_file_size);
    }
}

/// A seekable stdout for a tool whose writer seeks its own
/// output ([`StdoutSink::Seekable`]): a memfd on Linux, which
/// holds the bytes in memory and never touches the disk, read
/// back after the tool exits. A tool's writer that seeks back
/// (libtiff patches the TIFF header) needs a real file under
/// it, not a pipe.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn seekable_stdout() -> std::io::Result<File> {
    let fd = rustix::fs::memfd_create("crabcrop-tool-stdout", rustix::fs::MemfdFlags::CLOEXEC)?;
    Ok(File::from(fd))
}

/// [`seekable_stdout`] where memfd is unavailable: a private
/// temporary file, unlinked at once on Unix so only the open
/// descriptor holds it. `RLIMIT_FSIZE` is applied only where
/// `prlimit` exists, so here the read-back cap is the bound.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn seekable_stdout() -> std::io::Result<File> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut path = std::env::temp_dir();
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    path.push(format!(
        "crabcrop-tool-stdout-{}-{unique}",
        std::process::id()
    ));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    #[cfg(unix)]
    let _ = std::fs::remove_file(&path);
    Ok(file)
}

/// Read a seekable stdout sink back from its start, bounded by
/// `max_stdout`: a sink that passed the cap (where no
/// `RLIMIT_FSIZE` held it) fails the run as a piped stdout past
/// the cap does.
fn read_seekable(mut sink: File, max_stdout: usize) -> Result<Vec<u8>, ToolError> {
    sink.seek(SeekFrom::Start(0)).map_err(ToolError::Read)?;
    let mut buf = Vec::new();
    // One byte past the cap tells a sink filled to the brim
    // from one that passed it.
    sink.take(max_stdout as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(ToolError::Read)?;
    if buf.len() > max_stdout {
        return Err(ToolError::OutputCap(max_stdout));
    }
    Ok(buf)
}

/// Apply the resource limits to the calling process
/// itself (issue #447): the SVG worker caps itself as it
/// starts. `setrlimit` on oneself works on every Unix,
/// macOS included, unlike `prlimit` on another process
/// (macOS accepts the address-space limit but does not
/// enforce it; the CPU and core limits hold there).
/// A limit is never raised past the hard limit the process
/// inherited, and one the platform refuses is skipped (the
/// parent's wall-clock kill stays the bound that always
/// holds). Core dumps are switched off as well: a hostile
/// document that aborts the worker must not leave a core
/// file behind per request.
pub(crate) fn limit_self(cpu_limit: Duration, max_address_space: u64) {
    #[cfg(unix)]
    {
        use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
        let cap = |resource: Resource, value: u64| {
            let value = getrlimit(resource)
                .maximum
                .map_or(value, |max| max.min(value));
            let _ = setrlimit(
                resource,
                Rlimit {
                    current: Some(value),
                    maximum: Some(value),
                },
            );
        };
        cap(Resource::Cpu, cpu_limit.as_secs().max(1));
        cap(Resource::As, max_address_space);
        cap(Resource::Core, 0);
    }
    #[cfg(not(unix))]
    {
        let _ = (cpu_limit, max_address_space);
    }
}

/// Kill a child spawned as the leader of its own process
/// group, with the whole group, so nothing it started
/// outlives it. Best effort: a child that has already
/// exited is left for the caller's `wait` to reap.
pub(crate) fn kill_process_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        if let Some(pid) = i32::try_from(child.id())
            .ok()
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
    }
    let _ = child.kill();
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    /// An address-space cap no test tool comes near.
    const GENEROUS_ADDRESS_SPACE: u64 = 8 << 30;

    // The kernel limits exist only where prlimit does;
    // elsewhere limit_child is a no-op and this child
    // would spin until the watchdog kills it.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn cpu_limit_stops_a_spinning_child() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "while :; do :; done"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        limit_child(
            child.id(),
            Duration::from_secs(1),
            GENEROUS_ADDRESS_SPACE,
            None,
        );
        let started = std::time::Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if started.elapsed() > Duration::from_secs(6) {
                let _ = child.kill();
                panic!("the CPU limit did not stop the child");
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        assert!(!status.success(), "{status}");
        assert!(started.elapsed() < Duration::from_secs(6));
    }

    #[test]
    fn cpu_limit_scales_with_the_usable_cores() {
        let timeout = Duration::from_secs(30);
        assert_eq!(cpu_limit_for(timeout, 1), Duration::from_secs(65));
        assert_eq!(cpu_limit_for(timeout, 4), Duration::from_secs(155));
        assert_eq!(cpu_limit_for(timeout, 64), Duration::from_secs(1955));
        // Never below what the wall clock allows on the
        // host running the test.
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        assert!(tool_cpu_limit(timeout) > timeout * u32::try_from(cores).unwrap());
        // Absurd inputs saturate instead of overflowing.
        assert_eq!(cpu_limit_for(Duration::MAX, 4), Duration::MAX);
        assert_eq!(
            cpu_limit_for(timeout, usize::MAX),
            timeout * u32::MAX + TOOL_CPU_GRACE
        );
    }

    /// Not a test on its own: the multi-threaded spinner
    /// that `cpu_limit_lets_a_multi_threaded_child_finish`
    /// runs as its child, by re-running this test binary.
    /// The CPU limit counts every thread of one process,
    /// and no stock tool spins several threads on demand.
    #[test]
    #[ignore = "a helper the CPU limit test runs as its child"]
    fn spin_threads_helper() {
        let Ok(spec) = std::env::var("CRABCROP_TEST_SPIN") else {
            return;
        };
        let (threads, millis) = spec.split_once(':').unwrap();
        let threads: usize = threads.parse().unwrap();
        let until = std::time::Instant::now() + Duration::from_millis(millis.parse().unwrap());
        let spinners: Vec<_> = (0..threads)
            .map(|_| {
                std::thread::spawn(move || {
                    let mut n = 0u64;
                    while std::time::Instant::now() < until {
                        n = std::hint::black_box(n.wrapping_add(1));
                    }
                })
            })
            .collect();
        for spinner in spinners {
            spinner.join().unwrap();
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn cpu_limit_lets_a_multi_threaded_child_finish() {
        // Issue #406: a child that keeps every core busy for
        // less than its wall-clock timeout must finish. With
        // a 3 s timeout, the old limit (the timeout plus the
        // grace, 8 CPU seconds) killed a 4-thread spinner on
        // a 4-core host after about 2 s of its 2.5 s run.
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        let threads = cores.clamp(2, 16);
        let timeout = Duration::from_secs(3);
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "toolrun::tests::spin_threads_helper",
                "--ignored",
                "--test-threads=1",
                "--quiet",
            ])
            .env("CRABCROP_TEST_SPIN", format!("{threads}:2500"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        limit_child(
            child.id(),
            tool_cpu_limit(timeout),
            GENEROUS_ADDRESS_SPACE,
            None,
        );
        let started = std::time::Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            // Generous slack over the 2.5 s run for a loaded
            // test host; a kill shows up as a failed status
            // long before this.
            if started.elapsed() > Duration::from_secs(60) {
                let _ = child.kill();
                panic!("the spinner never finished");
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        assert!(status.success(), "the CPU limit killed the child: {status}");
        // The helper really ran its spin (a renamed helper
        // would otherwise pass here without spinning).
        assert!(
            started.elapsed() >= Duration::from_secs(2),
            "the spinner ended after {:?}",
            started.elapsed()
        );
    }

    /// Not a test on its own: the process that
    /// `limit_self_caps_the_calling_process` starts, by
    /// re-running this test binary, caps itself here and
    /// reports what the caps did through its exit code.
    #[test]
    #[ignore = "a helper the self-limit test runs as its child"]
    fn limit_self_helper() {
        let Ok(mode) = std::env::var("CRABCROP_TEST_LIMIT_SELF") else {
            return;
        };
        use rustix::process::{Resource, getrlimit};
        // A test run under a tighter inherited cap keeps it:
        // limit_self never raises a limit.
        let space = getrlimit(Resource::As)
            .maximum
            .map_or(2 << 30, |max| max.min(2 << 30));
        limit_self(Duration::from_secs(1), 2 << 30);
        if getrlimit(Resource::Cpu).current != Some(1)
            || getrlimit(Resource::Core).current != Some(0)
        {
            std::process::exit(3);
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if getrlimit(Resource::As).current != Some(space) {
            std::process::exit(3);
        }
        let _ = space;
        if mode == "spin" {
            let mut n = 0u64;
            loop {
                n = std::hint::black_box(n.wrapping_add(1));
            }
        }
        // Linux enforces the address-space cap: 4 GiB no
        // longer fits. (macOS accepts the limit but does not
        // enforce it, so only the read-back above runs there.)
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if Vec::<u8>::new().try_reserve_exact(4 << 30).is_ok() {
            std::process::exit(4);
        }
        std::process::exit(0);
    }

    #[test]
    fn limit_self_caps_the_calling_process() {
        // Issue #447: the SVG worker caps itself with
        // setrlimit as it starts. In a child (the caps are
        // permanent), the CPU, core, and address-space limits
        // read back as set, a 4 GiB reservation fails under
        // the 2 GiB cap, and a spinner dies at its CPU limit.
        let helper = |mode: &str| {
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "toolrun::tests::limit_self_helper",
                    "--ignored",
                    "--test-threads=1",
                    "--quiet",
                ])
                .env("CRABCROP_TEST_LIMIT_SELF", mode)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        };
        let status = helper("check").wait().unwrap();
        assert!(status.success(), "the caps did not hold: {status}");
        let mut spinner = helper("spin");
        let started = std::time::Instant::now();
        let status = loop {
            if let Some(status) = spinner.try_wait().unwrap() {
                break status;
            }
            if started.elapsed() > Duration::from_secs(30) {
                let _ = spinner.kill();
                panic!("the CPU limit did not stop the spinner");
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        assert!(!status.success(), "{status}");
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn address_space_limit_stops_a_greedy_child() {
        // The greedy child allocates 3 GiB after a short
        // delay, under a 1 GiB cap set the moment it
        // spawns: the allocation fails with a memory
        // error instead of growing into the cap. The
        // delay matters: the limit lands right after
        // spawn, so the child must still be starting when
        // it does (an instant allocator can finish inside
        // the spawn-to-limit window under load, which is
        // what an earlier dd-based version of this test
        // did, flakily). python3 is the suites' usual
        // helper interpreter; skip when it is absent.
        if Command::new("python3").arg("--version").output().is_err() {
            return;
        }
        let child = Command::new("python3")
            .args([
                "-c",
                "import time; time.sleep(0.5); x = bytearray(3 * 1024**3)",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        limit_child(child.id(), Duration::from_secs(30), 1 << 30, None);
        let out = child.wait_with_output().unwrap();
        assert!(!out.status.success(), "{}", out.status);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_seekable_stdout_keeps_output_a_writer_seeks_back_into() {
        // Issue #786: a tool whose writer seeks its stdout
        // (libtiff patches the TIFF header) cannot use a pipe,
        // where the seek fails. The seekable sink is a real
        // file, so the seek lands and the whole output, patched,
        // is read back. python3 is the suites' helper
        // interpreter; skip when it is absent.
        if Command::new("python3").arg("--version").output().is_err() {
            return;
        }
        // Write a header and a body, seek to the start, and
        // overwrite the header: 'NEWHEADER' replaces 'OLDHEADER'
        // in place, leaving 'NEWHEADER-body-'.
        let script = "import os\n\
             os.write(1, b'OLDHEADER')\n\
             os.write(1, b'-body-')\n\
             os.lseek(1, 0, os.SEEK_SET)\n\
             os.write(1, b'NEWHEADER')\n";
        let argv = ["-c", script];
        // The seekable sink carries the patched output whole.
        let run = run_tool(python_tool(&argv, StdoutSink::Seekable)).unwrap();
        assert!(run.status.success(), "{}: {}", run.status, run.stderr);
        assert_eq!(run.stdout, b"NEWHEADER-body-");
        // A pipe cannot be seeked: the lseek raises and the tool
        // exits nonzero, so a pipe could not carry a TIFF.
        let run = run_tool(python_tool(&argv, StdoutSink::Pipe)).unwrap();
        assert!(
            !run.status.success(),
            "a pipe stdout cannot be seeked: {:?}",
            run.stdout
        );
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_seekable_stdout_is_capped_by_its_file_size_limit() {
        // Issue #786: RLIMIT_FSIZE bounds the seekable sink, so a
        // tool that writes past the cap is stopped by the kernel
        // and the run fails, rather than the sink growing without
        // bound. dd writes 8 KiB under a 1 KiB cap.
        let argv = ["-c", "dd if=/dev/zero bs=1024 count=8 2>/dev/null"];
        match run_tool(shell_seekable(&argv, 1024)) {
            Ok(run) => assert!(
                !run.status.success(),
                "the cap must stop the writer: {run:?}"
            ),
            Err(ToolError::OutputCap(_)) => {}
            Err(e) => panic!("unexpected error: {e:?}"),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_tool_runs_under_its_own_cap_with_no_core_files_and_the_highest_oom_score() {
        // The tool reads its own limits and OOM score once
        // the runner has set them (the pause covers the
        // spawn-to-limit window): the address-space cap its
        // command names, not a shared one, core files off,
        // and the highest OOM score, so a host short of
        // memory has the kernel end the tool before the
        // server.
        let argv = [
            "-c",
            "sleep 0.3; cat /proc/$$/oom_score_adj; \
             grep -E '^Max (address space|core file size)' /proc/$$/limits",
        ];
        let mut command = shell(&argv, ToolInput::Bytes(b""));
        command.max_address_space = 3 << 30;
        let run = run_tool(command).unwrap();
        assert!(run.status.success(), "{}: {}", run.status, run.stderr);
        let report = String::from_utf8(run.stdout).unwrap();
        let limit = |name: &str| {
            let line = report
                .lines()
                .find(|line| line.starts_with(name))
                .unwrap_or_else(|| panic!("no {name} line: {report}"));
            let fields: Vec<&str> = line[name.len()..].split_whitespace().collect();
            (fields[0].to_string(), fields[1].to_string())
        };
        assert_eq!(report.lines().next(), Some("1000"), "{report}");
        let cap = (3u64 << 30).to_string();
        assert_eq!(limit("Max address space"), (cap.clone(), cap), "{report}");
        assert_eq!(
            limit("Max core file size"),
            ("0".to_string(), "0".to_string()),
            "{report}"
        );
    }

    /// A shell one-liner as a tool run, under generous
    /// bounds.
    fn shell<'a>(script: &'a [&'a str; 2], input: ToolInput<'a>) -> ToolCommand<'a> {
        ToolCommand {
            program: Path::new("/bin/sh"),
            args: script,
            input,
            stdout: StdoutSink::Pipe,
            max_stdout: 64 * 1024,
            max_stderr: 64 * 1024,
            deadline: std::time::Instant::now() + Duration::from_secs(20),
            cpu_limit: Duration::from_secs(20),
            max_address_space: GENEROUS_ADDRESS_SPACE,
        }
    }

    /// A shell one-liner whose stdout is the seekable sink, for
    /// the TIFF-render path's mechanism (issue #786).
    fn shell_seekable<'a>(script: &'a [&'a str; 2], max_stdout: usize) -> ToolCommand<'a> {
        ToolCommand {
            stdout: StdoutSink::Seekable,
            max_stdout,
            ..shell(script, ToolInput::Bytes(b""))
        }
    }

    /// A `python3` one-liner under generous bounds, to `stdout`.
    fn python_tool<'a>(script: &'a [&'a str; 2], stdout: StdoutSink) -> ToolCommand<'a> {
        ToolCommand {
            program: Path::new("python3"),
            args: script,
            input: ToolInput::Bytes(b""),
            stdout,
            max_stdout: 64 * 1024,
            max_stderr: 64 * 1024,
            deadline: std::time::Instant::now() + Duration::from_secs(20),
            cpu_limit: Duration::from_secs(20),
            max_address_space: GENEROUS_ADDRESS_SPACE,
        }
    }

    /// The directory a run's stdout names, resolved the way
    /// the tool's `pwd -P` resolves it.
    fn printed_dir(run: &ToolRun) -> std::path::PathBuf {
        assert!(run.status.success(), "{}: {}", run.status, run.stderr);
        let printed = String::from_utf8(run.stdout.clone()).unwrap();
        std::fs::canonicalize(printed.trim()).unwrap()
    }

    #[test]
    fn tools_run_in_the_temporary_directory() {
        // Issue #481: every tool's working directory is the
        // temporary directory, never the server's own.
        let run = run_tool(shell(&["-c", "pwd -P"], ToolInput::Bytes(b""))).unwrap();
        assert_eq!(
            printed_dir(&run),
            std::fs::canonicalize(std::env::temp_dir()).unwrap()
        );
    }

    #[test]
    fn a_missing_temporary_directory_does_not_fail_the_run() {
        // A TMPDIR that names no directory used to fail every
        // run at spawn, with an error that blamed the program.
        // The tool now runs where the server runs.
        let scratch = crate::test_support::scratch_dir("toolrun-missing");
        let missing = scratch.join("missing");
        assert!(!missing.exists());
        let run = run_tool_in(shell(&["-c", "pwd -P"], ToolInput::Bytes(b"")), &missing).unwrap();
        assert_eq!(
            printed_dir(&run),
            std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap()
        );
    }

    #[test]
    fn a_timeout_kills_the_whole_process_group() {
        // Every tool, not only the encoder (audit R2-31): a
        // wrapper that forks a long-lived grandchild and waits
        // on it is killed at the deadline, grandchild and all.
        // A fresh directory: a file left by an earlier run
        // would name some other process, alive or not.
        let dir = crate::test_support::scratch_dir("toolrun-group");
        let pid_file = dir.join("grandchild.pid");
        let script = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
        let argv = ["-c", script.as_str()];
        let mut command = shell(&argv, ToolInput::Bytes(b""));
        command.deadline = std::time::Instant::now() + Duration::from_millis(300);
        let started = std::time::Instant::now();
        let err = run_tool(command).unwrap_err();
        assert!(matches!(err, ToolError::TimedOut), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(5));
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        let _ = std::fs::remove_file(&pid_file);
        // Signal 0 finds nothing once the grandchild is gone;
        // give the kill a moment to land before concluding.
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
        {
            assert!(
                std::time::Instant::now() < until,
                "grandchild {} survived the process-group kill",
                pid.trim()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    fn late_readers_still_deliver_the_whole_output() {
        // Issue #566: after the tool exited, the run waited
        // 2 s for stdout and then 200 ms for stderr, and took
        // what had not arrived as empty. Readers held past
        // both still deliver, because the run waits for them
        // until its deadline.
        let hold = Duration::from_millis(2500);
        let _hold = hold_readers(hold, hold);
        let argv = ["-c", "printf out; printf err >&2; exit 3"];
        let started = std::time::Instant::now();
        let run = run_tool(shell(&argv, ToolInput::Bytes(b""))).unwrap();
        assert_eq!(run.status.code(), Some(3));
        assert_eq!(run.stdout, b"out");
        assert_eq!(run.stderr, "err");
        assert_eq!(run.stderr_excerpt(), "err");
        // The readers really were held: a hook that held
        // nothing would pass the checks above.
        assert!(started.elapsed() >= hold, "{:?}", started.elapsed());
    }

    #[test]
    fn a_child_holding_a_pipe_ends_the_run_at_the_deadline() {
        // Issue #263, with the wait of issue #566: the tool
        // exits at once, but a child it left running holds
        // stderr (then stdout) open. The run still ends at
        // its deadline, and the group kill takes the child.
        for (held, closed) in [("stderr", ">/dev/null"), ("stdout", "2>/dev/null")] {
            let dir = crate::test_support::scratch_dir("toolrun-held-pipe");
            let pid_file = dir.join("child.pid");
            let script = format!(
                "sleep 30 {closed} </dev/null & echo $! > '{}'; exit 0",
                pid_file.display()
            );
            let argv = ["-c", script.as_str()];
            let mut command = shell(&argv, ToolInput::Bytes(b""));
            command.deadline = std::time::Instant::now() + Duration::from_millis(500);
            let started = std::time::Instant::now();
            let err = run_tool(command).unwrap_err();
            assert!(matches!(err, ToolError::TimedOut), "{held}: {err:?}");
            assert!(started.elapsed() < Duration::from_secs(5), "{held}");
            let pid = std::fs::read_to_string(&pid_file).unwrap();
            // Signal 0 finds nothing once the child is gone;
            // give the kill a moment to land before concluding.
            let until = std::time::Instant::now() + Duration::from_secs(5);
            while Command::new("kill")
                .args(["-0", pid.trim()])
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
            {
                assert!(
                    std::time::Instant::now() < until,
                    "{held}: child {} survived the process-group kill",
                    pid.trim()
                );
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    }

    #[test]
    fn the_excerpt_is_the_end_of_stderr() {
        // Issue #481: error text quotes the last 500
        // characters of stderr, where a tool reports its
        // failure, even past the head the run keeps.
        let argv = [
            "-c",
            "head -c 100000 /dev/zero | tr '\\000' x >&2; echo 'the real failure' >&2; exit 1",
        ];
        let mut command = shell(&argv, ToolInput::Bytes(b""));
        command.max_stderr = 1024;
        let run = run_tool(command).unwrap();
        assert!(!run.status.success());
        assert_eq!(run.stderr.len(), 1024);
        assert!(run.stderr_truncated);
        let excerpt = run.stderr_excerpt();
        assert!(excerpt.ends_with("xthe real failure"), "{excerpt}");
        // The last 500 characters, less the final newline the
        // trim drops.
        assert_eq!(excerpt.chars().count(), 499);
    }

    #[test]
    fn the_excerpt_counts_characters_and_trims() {
        assert_eq!(excerpt(""), "no error output");
        assert_eq!(excerpt(" \n\t\n"), "no error output");
        assert_eq!(excerpt("  short failure\n"), "short failure");
        // Characters, not bytes: 600 two-byte characters keep
        // their last 500, whole.
        let text = format!("{}{}", "a".repeat(10), "\u{e9}".repeat(600));
        assert_eq!(excerpt(&text), "\u{e9}".repeat(500));
        // Whitespace inside the last 500 counts; only the
        // edges are trimmed.
        let text = format!("{}end\n{}", "b".repeat(600), " ".repeat(10));
        let quoted = excerpt(&text);
        assert!(quoted.ends_with("bend"), "{quoted}");
        assert_eq!(quoted.chars().count(), 500 - 10 - 1);
    }
}
