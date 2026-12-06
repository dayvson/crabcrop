//! crabcrop: on-demand image optimization.
//!
//! The `crabcrop` binary. With no arguments it reads its
//! configuration from the environment, builds the server
//! from the library's modules, and serves signed image URLs
//! of the form `/<signature>/<operations...>/<image-url>`.
//! When the first argument names a CLI verb, that verb runs
//! instead of the server (see [`cli`]). The server also
//! starts this binary as its SVG worker, with
//! `--svg-worker` (see `crabcrop::svg`).
//!
//! Boot is three steps (issue #477): [`Config::from_env`]
//! (in `config.rs`) reads and validates every setting,
//! [`open_stores`] and [`build_state`] build the stores and
//! providers from them, and `run` binds and serves. Every
//! environment variable is documented in
//! `docs/configuration.md`, the single reference for
//! configuration.

#![forbid(unsafe_code)]

// Global allocator: jemalloc, via tikv-jemallocator (issue #801).
// jemalloc keeps freed pages in per-arena caches and purges them on
// a decay timer rather than returning each allocation to the system
// on free, which lowers allocator cost on the hit and render paths.
// The unsafe `GlobalAlloc` implementation lives in the crate, so this
// binary keeps `#![forbid(unsafe_code)]`.
//
// It is the default `jemalloc` feature: `--no-default-features` builds
// without it and falls back to the system allocator (glibc on the
// shipped Linux images), where issue #690 below applies.
#[cfg(all(not(target_env = "msvc"), feature = "jemalloc"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

// The modules live in the library target (`src/lib.rs`);
// importing them at the crate root lets every `crate::`
// path in this file and in `config.rs` resolve to them.
use crabcrop::{
    ai, cache, cli, credentials, engine, frames, loader, observe, pdf, provenance, quality,
    s3store, server, sigv4, storage, svg, text, upload, url, video,
};

/// Print one boot line on standard output, as `println!` does,
/// without its panic (issue #707). Defined before `mod config` so
/// that the configuration's own boot lines use it too.
macro_rules! boot_line {
    ($($arg:tt)*) => {
        $crate::print_boot_line(format_args!($($arg)*))
    };
}

/// Write one line on standard error without `eprintln!`'s
/// panic: the library's `stderr_line!` (issue #738), defined
/// here as well, before `mod config`, so that the binary's
/// tests keep the lines in their captured output.
macro_rules! stderr_line {
    ($($arg:tt)*) => {
        $crate::print_stderr_line(format_args!($($arg)*))
    };
}

mod config;

/// What the binary's [`stderr_line!`] writes with: the
/// library's `observe::print_stderr_line`, which drops a line
/// standard error does not take. In the tests, `eprintln!`
/// keeps the lines in the test's captured output, as the
/// library's own tests do.
fn print_stderr_line(line: std::fmt::Arguments<'_>) {
    #[cfg(test)]
    eprintln!("{line}");
    #[cfg(not(test))]
    crabcrop::observe::print_stderr_line(line);
}

/// What [`boot_line!`] prints with. `println!` panics when a write
/// to standard output fails, and the boot lines are written before
/// the server serves, so a reader of the pipe that went away during
/// boot (a log collector that exited) ended the server there, where
/// the request log only counts the lines it could not write. A boot
/// line that fails is lost instead, stderr says so once, and the
/// boot goes on. In the tests, `println!` keeps the lines in the
/// test's captured output.
fn print_boot_line(line: std::fmt::Arguments<'_>) {
    #[cfg(test)]
    println!("{line}");
    #[cfg(not(test))]
    {
        use std::io::Write as _;
        use std::sync::atomic::{AtomicBool, Ordering};
        static TOLD: AtomicBool = AtomicBool::new(false);
        if let Err(e) = writeln!(std::io::stdout().lock(), "{line}")
            && !TOLD.swap(true, Ordering::Relaxed)
        {
            let _ = writeln!(
                std::io::stderr().lock(),
                "crabcrop: cannot write the boot lines to standard output: {e}"
            );
        }
    }
}

use std::env;
use std::sync::Arc;

use crate::ai::UpscaleProvider;
use crate::cache::Cache;
use crate::config::{
    AiConfig, ClipConfig, Config, ConfigError, DetectConfig, DetectorDeclaration, DetectorKind,
    LabelsDecl, ModerationConfig, OcrConfig, PdfConfig, ProvenanceConfig, SegmentConfig,
    VideoConfig, parse_detector_declarations, with_causes,
};
use crate::engine::Engine;
use crate::loader::Loader;
use crate::observe::{Metrics, RequestLog};
use crate::server::{AppState, Providers, app};

fn main() {
    // An SVG worker (issue #447) is this binary started by
    // the server to parse and render one document: it caps
    // itself and exits without a runtime or configuration,
    // so it branches before either exists.
    if crabcrop::svg::is_worker_invocation() {
        std::process::exit(crabcrop::svg::worker_main());
    }
    // The worker branched off above and stays dumpable: its
    // environment holds no secret, and it sets its own OOM
    // score through `/proc`.
    not_dumpable();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            stderr_line!("crabcrop: cannot start the async runtime: {e}");
            std::process::exit(1);
        }
    };
    // A server that has drained (issue #463) stops its
    // runtime by the drain's deadline: blocking work nothing
    // tracks, such as a disk write whose request went or a
    // render past the grace, gets what is left of the grace
    // and is then left behind. Dropping the runtime would
    // wait for that work without bound, past the deadline.
    if let Some(deadline) = runtime.block_on(start()) {
        runtime.shutdown_timeout(deadline.saturating_duration_since(std::time::Instant::now()));
    }
}

/// Mark the process non-dumpable on Linux (issue #605),
/// before any child starts. The children the server starts
/// (the SVG and AVIF worker, and the tools) run as its user.
/// Without this, a compromised child could read the server's
/// secrets from `/proc/<pid>/environ`, read its memory, or
/// attach to it. Now only a privileged process can, such as
/// one with `CAP_SYS_PTRACE`, and the server leaves no core
/// dump. A child is dumpable again once its exec completes,
/// so the server can still set a tool's OOM score (see
/// `toolrun::limit_child`), and the worker its own. This
/// does not stop a child from signalling the server or
/// reading its files: only a separate user or a sandbox
/// would (see SECURITY.md).
fn not_dumpable() {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Err(e) =
        rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)
    {
        stderr_line!("crabcrop: cannot mark the process non-dumpable: {e}");
    }
}

/// The block [`raise_malloc_thresholds`] takes and gives
/// back: just under the 32 MiB that is the most glibc's
/// malloc raises its mmap threshold to, so the block still
/// counts once its header and page rounding are added.
const MALLOC_THRESHOLD_BLOCK: usize = 32 * 1024 * 1024 - 64 * 1024;

/// Put glibc's malloc where a long-running server ends up,
/// before the first request (issue #690).
///
/// A render takes a few frame-sized blocks (the decoded
/// source, the resizer's intermediate, the result) and
/// frees them when it is done. glibc decides by two
/// thresholds what that costs. A block at or over the mmap
/// threshold is mapped from the kernel and unmapped when
/// freed. Smaller blocks come from a heap, and once more
/// than the trim threshold is free at the top of a heap,
/// that memory goes back to the kernel. Both start low
/// (128 KiB) and glibc raises them by itself: each time an
/// mmapped block is freed, the mmap threshold becomes that
/// block's size and the trim threshold twice that, up to
/// 32 MiB and 64 MiB.
///
/// So a server that has only decoded 2400x1600 sources (an
/// 11.5 MB block) trims at 23 MB. A render whose blocks
/// total more than that, a resize to 1600 wide or a
/// full-size rotation, hands them back at the end of every
/// request and takes them from the kernel again at the
/// next: about 6,000 page faults, 10 ms of a 38 ms request.
/// The first source of 6 megapixels or more ends that for
/// the life of the process, since the thresholds only go
/// up. This does at boot what that source would do: it
/// takes one block just under 32 MiB and frees it, without
/// touching it, so no memory is used.
///
/// From then on the process keeps up to 64 MiB of freed
/// memory at the top of each of malloc's heaps, as it does
/// today once a large source has come through, instead of
/// handing it back between requests. Blocks of 32 MiB and
/// more (a decoded source past about 10 megapixels) are
/// still mapped and unmapped each time: no threshold
/// changes that.
///
/// Other allocators (musl, macOS) have no such thresholds:
/// there this allocates and frees a block and changes
/// nothing. A failed allocation is ignored.
///
/// Since issue #801 the default `jemalloc` feature sets
/// jemalloc as the global allocator, and jemalloc holds freed
/// frame buffers on its own decay timer, which supersedes
/// these thresholds (and keeps the steady-state footprint
/// lower than the glibc arenas did): under that feature this
/// allocates and frees a block through jemalloc and does
/// nothing. It is live only in a `--no-default-features` build
/// that falls back to the system allocator (and on the `msvc`
/// target, which sets no global allocator either way).
fn raise_malloc_thresholds() {
    let mut block: Vec<u8> = Vec::new();
    if block.try_reserve_exact(MALLOC_THRESHOLD_BLOCK).is_ok() {
        // Kept from being optimized away with the free
        // that follows it: the pair is the point.
        std::hint::black_box(&mut block);
    }
}

/// Run a CLI verb, or the server. For the server, returns
/// the deadline by which its runtime must stop.
async fn start() -> Option<std::time::Instant> {
    // CLI verbs run instead of the server when the first
    // argument names one, and only a bare `crabcrop` starts
    // the server, which reads the environment and takes no
    // arguments. Every argument goes to the CLI: past the
    // help and version flags, a first argument that names
    // no verb, a flag included, is an "unknown verb" error,
    // never a server start. `crabcrop sgin ...` and
    // `crabcrop --verison` must not silently bind the port
    // and serve (#470).
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if !argv.is_empty() {
        match cli::exec(&argv).await {
            Ok(out) => {
                if !out.is_empty() {
                    println!("{out}");
                }
            }
            Err(e) => {
                eprintln!("crabcrop: {e}");
                std::process::exit(1);
            }
        }
        return None;
    }
    // Before the first render: the allocator keeps freed
    // frame buffers from the start (see the function).
    raise_malloc_thresholds();
    // The server parses and renders every SVG in a worker
    // started from its own binary (issue #447).
    let worker = match crabcrop::svg::WorkerCommand::current_binary() {
        Ok(worker) => worker,
        Err(e) => {
            stderr_line!("crabcrop: cannot locate this binary to start SVG workers: {e}");
            std::process::exit(1);
        }
    };
    match run(worker).await {
        Ok(deadline) => Some(deadline),
        Err(e) => {
            stderr_line!("crabcrop: {e}");
            std::process::exit(1);
        }
    }
}

/// Boot from the process environment, then serve until a
/// signal stops the server, its SVG work in workers started
/// from `worker`. Returns the deadline by which the runtime
/// must stop.
async fn run(
    worker: crabcrop::svg::WorkerCommand,
) -> Result<std::time::Instant, Box<dyn std::error::Error>> {
    let config = Config::from_env(|name| env::var(name).ok())?;
    // The workers take their address-space cap from the
    // configuration (issue #738), before anything is built
    // that could render an SVG.
    crabcrop::svg::isolate_in_child(crabcrop::svg::WorkerCommand {
        max_address_space: config.svg_worker_address_space,
        ..worker
    });
    // The result stores open, and then the listener binds,
    // before the AI preload: a taken port or an unwritable
    // directory is a cheap failure and should not wait for
    // the model embedding passes to be paid first (bind
    // early, serve late).
    let stores = open_stores(&config)?;
    // The listen address is `CRABCROP_BIND` (issue #592),
    // every IPv4 interface by default; an IPv6 address takes
    // IPv4 connections too (issue #715).
    let address = std::net::SocketAddr::new(config.bind, config.port);
    let listener = crate::server::bind_listener(address)
        .await
        .map_err(|e| format!("cannot listen on {address}: {e}"))?;
    // The port the listener holds, which the listening line
    // names: the configured one, or for PORT=0 the free port
    // the kernel picked (issue #536).
    let port = listener.local_addr()?.port();
    let state = build_state(&config, stores)?;
    // The request and source posture (issue #590), with a
    // warning when unsigned URLs may fetch from any host.
    boot_line!("{}", config.posture_line());
    if let Some(warning) = config.posture_warning() {
        stderr_line!("warning: {warning}");
    }
    boot_line!(
        "source fetch: cap {} MB, timeout {}s, buffer budget {} MB",
        config.fetch_cap_mb,
        config.fetch_timeout_secs,
        config.source_buffer_bytes / (1024 * 1024)
    );
    boot_line!(
        "decode buffer budget: {} MB",
        config.decode_buffer_bytes / (1024 * 1024)
    );
    boot_line!("{}", state.render_pool.describe());
    boot_line!("{}", config.connections_line());
    boot_line!("configuration fingerprint: {}", state.config_fingerprint);
    // Credentials from the container endpoint (issue #709) are
    // fetched before the first AWS request, the tombstone read
    // below, and refreshed in the background from then on. The
    // static keys need nothing here.
    if let Some(creds) = &config.sources.aws_creds
        && let Some(line) = creds.start().await
    {
        if line.starts_with("warning: ") {
            stderr_line!("{line}");
        } else {
            boot_line!("{line}");
        }
    }
    // Purges recorded in the shared bucket hold here before
    // the first request (issue #461). A slow or hanging
    // store holds the first request, and the listening line,
    // for 10 s at most (issue #549).
    crate::server::start_purge_tombstones(&state).await;
    let background = state.background.clone();
    let disk = state.store.clone();
    // The disk tier's boot scan has had this long, the binding
    // and the steps above included (issue #708). One that has
    // ended serves its entries from the first request; one
    // that has not goes on in the background, and its watch
    // logs it from the listening line on.
    let scanning = match (&disk, &config.result_storage) {
        (Some(store), Some(storage)) => {
            let store = store.clone();
            let report = tokio::task::spawn_blocking(move || {
                store.wait_scan(store.boot_deadline(), crate::storage::ScanPhase::ended)
            })
            .await?;
            match &report.phase {
                crate::storage::ScanPhase::Done => {
                    boot_line!("{}", disk_scan_done(&storage.dir, storage.max_mb, &report));
                    None
                }
                crate::storage::ScanPhase::Failed(e) => {
                    stderr_line!("{}", disk_scan_failed(&storage.dir, e));
                    None
                }
                crate::storage::ScanPhase::Stopped => None,
                _ => {
                    stderr_line!("warning: {}", disk_scan_running(&storage.dir, &report));
                    Some((storage.dir.clone(), storage.max_mb))
                }
            }
        }
        _ => None,
    };
    // From the listening line on, every line on standard
    // output goes through the request log (issue #642), so
    // the shutdown's lines come after the request lines
    // logged before them.
    let log = state.request_log.clone();
    let signalled = shutdown_signal();
    boot_line!("crabcrop listening on port {port}");
    if let (Some(store), Some((dir, max_mb))) = (&disk, scanning) {
        watch_disk_scan(store.clone(), log.clone(), dir, max_mb);
    }
    // Shutdown (issue #463): at SIGTERM or Ctrl-C the
    // listener closes, idle connections close, and requests
    // in flight finish; then the background work they and
    // earlier requests left (renders whose client left
    // after they started, shared-tier write-throughs,
    // purges whose caller left) finishes, and then the disk
    // tier's background work (issue #572: group updates to
    // entry files and deletions of purged files). One
    // deadline, the grace from the signal on, bounds every
    // wait, and the process exits at it with whatever is still
    // running. A second signal ends the drain at once. The
    // accept loop (issue #607) bounds each connection's header
    // and idle time and caps how many are open.
    let shutdown_grace = std::time::Duration::from_secs(config.shutdown_grace_secs);
    let stop = tokio_util::sync::CancellationToken::new();
    // The requests in flight, which a drain that ends before
    // they do counts as cut off (issue #715).
    let in_flight = crate::server::RequestsInFlight::default();
    let mut serve = std::pin::pin!(crate::server::serve_connections(
        listener,
        app(state),
        config.connections,
        stop.clone(),
        in_flight.clone()
    ));
    tokio::select! {
        () = &mut serve => {
            // The accept loop ended with no signal: there
            // is nothing to drain, but the lines the
            // requests left are written before the exit.
            log.finish(None, crate::observe::SHUTDOWN_WAIT).await;
            return Ok(std::time::Instant::now());
        }
        () = signalled => stop.cancel(),
    }
    let deadline = tokio::time::Instant::now() + shutdown_grace;
    let signalled_again = shutdown_signal();
    log.line(&format!(
        "shutdown: draining requests and background work for up to {}s",
        shutdown_grace.as_secs()
    ));
    // A boot scan still running stops at its next file (issue
    // #708): the next boot scans the directory again.
    if let Some(purges) = disk.as_ref().and_then(|disk| disk.stop_scan()) {
        for line in disk_scan_stopped(purges) {
            stderr_line!("{line}");
        }
    }
    let drain = async {
        // The requests still in flight at the deadline are
        // counted below, with the rest of what is cut off.
        let _ = tokio::time::timeout_at(deadline, serve).await;
        let left = background.drain(deadline).await;
        let disk_left = match &disk {
            Some(disk) => disk.settle(deadline).await,
            None => Default::default(),
        };
        (left, disk_left)
    };
    // The runtime stops by `stop_by`: the deadline after a
    // drain, at once after a second signal.
    let ((left, disk_left), when, stop_by) = tokio::select! {
        left = drain => (left, "at the deadline", deadline.into_std()),
        () = signalled_again => {
            stderr_line!("shutdown: a second signal ends the drain; what is still running is cut off");
            let disk_left = disk.as_ref().map(|disk| disk.backlog()).unwrap_or_default();
            ((background.running(), disk_left), "at the second signal", std::time::Instant::now())
        }
    };
    // The requests still in flight: their handler runs, or
    // their response is still being sent. The runtime stops
    // them with the rest by `stop_by`.
    let requests = in_flight.count();
    if requests > 0 {
        stderr_line!("shutdown: {requests} requests still in flight {when} are cut off");
    }
    if left.writes > 0 {
        stderr_line!(
            "shutdown: {} background writes still running {when} are dropped",
            left.writes
        );
    }
    if left.renders > 0 {
        // A render whose client had gone, cut off before it
        // was stored: the next request for it renders it.
        stderr_line!(
            "shutdown: {} renders whose client left, still running {when}, are dropped unstored",
            left.renders
        );
    }
    // Disk work left undone (issue #572), and what each kind
    // costs after a restart.
    if disk_left.deletions > 0 {
        stderr_line!(
            "shutdown: {} purged disk entries are not deleted yet; the next boot indexes them again, so send those purges again, by URL for an entry a group purge removed before it had caught up with the group",
            disk_left.deletions
        );
    }
    if disk_left.behind > 0 {
        stderr_line!(
            "shutdown: {} disk entries have not caught up with cache groups learned since they were written; after a restart a purge of those groups does not reach them",
            disk_left.behind
        );
    }
    if disk_left.owed > 0 {
        stderr_line!(
            "shutdown: {} bucket copies may lack a cache group whose write was skipped; a restart forgets this",
            disk_left.owed
        );
    }
    if left.walks > 0 {
        // A walk cut short leaves its purge's bucket
        // tombstone in force (issue #461): copies it covers
        // stay misses until a later purge of the target
        // finishes its walk. A purge whose tombstone the
        // bucket refused held in this process only.
        log.line(&format!(
            "shutdown: stopping {} background purge walks; a purge whose tombstone reached the bucket stays in force",
            left.walks
        ));
    }
    // The last line, after every line still queued (issue
    // #642). A standard output that is read takes the queue
    // at once; one that does not holds the exit for
    // `SHUTDOWN_WAIT` at most, past the grace if the drain
    // used it up, and the lines it did not take are lost.
    let limit = crate::observe::SHUTDOWN_WAIT;
    let unwritten = log.finish(Some("shutdown: done"), limit).await;
    if unwritten > 0 {
        stderr_line!(
            "shutdown: standard output did not take the log within {}s; the last {unwritten} log lines are not written",
            limit.as_secs()
        );
    }
    Ok(stop_by)
}

/// Permits on the AI gate: a render whose operations run a
/// model (issue #379) and a meta annotation each hold one,
/// so at most two inferences run at once and a burst of
/// them cannot starve the transform pipeline. The video
/// gate mirrors it (`video::GATE_PERMITS`).
const AI_GATE_PERMITS: usize = 2;

/// Permits on the animation gate (issue #231): animated
/// WebP encodes, among the slowest work the engine does,
/// run one at a time, on top of the slow lane (issue #324).
const ANIM_GATE_PERMITS: usize = 1;

/// Permits on the probe gate: heavy `/explain` probes (an
/// SVG's parse in a worker process, an AVIF's decode, a
/// HEIC's item graph walk, a JPEG XL's header read through
/// its colour encoding) run on blocking threads, at most
/// two at once, so a burst of explain requests cannot
/// occupy the async runtime or start a worker per request.
const PROBE_GATE_PERMITS: usize = 2;

/// The result stores a configuration names, opened (see
/// [`open_stores`]) for [`build_state`].
struct Stores {
    /// Disk result storage (`CRABCROP_RESULT_STORAGE_DIR`).
    disk: Option<Arc<crate::storage::DiskStore>>,
    /// Shared result storage (`CRABCROP_RESULT_BUCKET`).
    shared: Option<Arc<crate::s3store::S3Store>>,
}

/// Open the result stores a validated configuration names,
/// each printing its line. `run` opens them before it binds
/// the listener, as boot always has, and before
/// [`build_state`] loads any model: a store that does not
/// open is a cheap failure, reported ahead of a taken port.
/// The disk tier's boot scan goes on in the background (issue
/// #708); `run` waits for it before it serves, up to the
/// store's boot deadline.
fn open_stores(config: &Config) -> Result<Stores, ConfigError> {
    // The entry MAC key for the persistent tiers (issue
    // #190): derived from the current signing secret, so
    // entries planted by anyone without it read as misses,
    // and a secret rotation invalidates the old entries
    // rather than serving content authenticated under a
    // retired key.
    // Each store keeps its own copy, zeroed when it is
    // dropped, and this one is zeroed when boot is done with it.
    let entry_key = zeroize::Zeroizing::new(crate::url::entry_key(&config.keyring.current));
    // Disk result storage, bounded by its own budget.
    let disk = match &config.result_storage {
        // A budget of 0 is no disk tier (issue #708): the
        // directory is not created, probed or read.
        Some(storage) if storage.max_bytes == 0 => {
            boot_line!("{}", disk_tier_off(&storage.dir));
            None
        }
        Some(storage) => {
            // The store checks its directory and indexes what
            // a previous run left behind on a thread of its own
            // (issue #708). The check is waited for here, before
            // the listener binds, so a directory that cannot be
            // written is a cheap failure, as it always was; one
            // that does not answer holds the boot for
            // `BOOT_SCAN_WAIT` at most.
            let store = crate::storage::DiskStore::start(
                std::path::Path::new(&storage.dir),
                storage.max_bytes,
                entry_key.to_vec(),
            );
            let checked = store.wait_scan(store.boot_deadline(), |phase| {
                *phase != crate::storage::ScanPhase::Checking
            });
            if let crate::storage::ScanPhase::Failed(e) = &checked.phase {
                return Err(ConfigError::build(
                    Some("CRABCROP_RESULT_STORAGE_DIR"),
                    e.clone(),
                ));
            }
            boot_line!(
                "{}",
                disk_scan_started(&storage.dir, storage.max_mb, &checked.phase)
            );
            Some(store)
        }
        None => None,
    };
    // Shared result storage (issue #142): the bucket tier
    // reuses the source S3 configuration (endpoint, region,
    // and the AWS credentials from the environment).
    let shared = match &config.result_bucket {
        Some(shared) => {
            let store = crate::s3store::S3Store::new(
                shared.bucket.clone(),
                shared.prefix.clone(),
                config.sources.s3_endpoint.clone(),
                config.sources.s3_region.clone(),
                config.sources.aws_creds.clone(),
                entry_key.to_vec(),
            )
            .map_err(|e| {
                ConfigError::build(
                    Some("CRABCROP_RESULT_BUCKET"),
                    format!(
                        "cannot build the shared result store client: {}",
                        with_causes(&e)
                    ),
                )
            })?;
            boot_line!("shared result storage: bucket {}", shared.bucket);
            Some(Arc::new(store))
        }
        None => None,
    };
    Ok(Stores { disk, shared })
}

/// How often a boot scan that outlasts the boot logs that it
/// is still running (issue #708).
const SCAN_PROGRESS_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

/// The boot line for a disk tier with a budget of 0 (issue
/// #708).
fn disk_tier_off(dir: &str) -> String {
    format!("result storage: off, CRABCROP_RESULT_STORAGE_MAX_MB is 0, so {dir} is not used")
}

/// The boot line for a disk tier once its directory answered,
/// or the boot stopped waiting for it: its budget, and what its
/// boot scan does (issue #708).
fn disk_scan_started(dir: &str, max_mb: usize, phase: &crate::storage::ScanPhase) -> String {
    let doing = match phase {
        crate::storage::ScanPhase::Checking => "waiting for the directory to answer",
        _ => "scanning the entries a previous run left",
    };
    format!("result storage at {dir}: budget {max_mb} MB, {doing}")
}

/// The line for a boot scan that ended: what it indexed, how
/// long it took to read how many files, and how many it
/// deleted, could not delete and skipped (issue #708).
fn disk_scan_done(dir: &str, max_mb: usize, report: &crate::storage::ScanReport) -> String {
    let undeleted = match report.undeleted {
        0 => String::new(),
        n => format!(", could not delete {n}"),
    };
    format!(
        "result storage at {dir}: {} entries, {} bytes, budget {max_mb} MB; the boot scan read {} files in {:.1}s, deleted {}{undeleted} and skipped {}",
        report.entries,
        report.bytes,
        report.files,
        report.elapsed.as_secs_f64(),
        report.deleted,
        report.skipped()
    )
}

/// The line for a directory check that failed once the boot
/// had gone on without it (issue #708).
fn disk_scan_failed(dir: &str, error: &str) -> String {
    format!("result storage at {dir}: {error}; the disk tier stays off until a restart")
}

/// The line for a boot scan still running (issue #708), at the
/// boot's deadline and every [`SCAN_PROGRESS_EVERY`] after.
fn disk_scan_running(dir: &str, report: &crate::storage::ScanReport) -> String {
    let secs = report.elapsed.as_secs();
    match report.phase {
        crate::storage::ScanPhase::Checking => format!(
            "result storage at {dir}: the directory has not answered after {secs}s; until it does, the disk tier serves and stores nothing"
        ),
        _ => format!(
            "result storage at {dir}: the boot scan is still running after {secs}s, {} files read; until it ends, an entry it has not indexed is a miss",
            report.files
        ),
    }
}

/// The shutdown's lines for a boot scan it stopped, which held
/// `purges` purges sent while it ran (issue #708).
fn disk_scan_stopped(purges: usize) -> Vec<String> {
    let mut lines = vec![
        "shutdown: the disk tier's boot scan had not ended and stops; the next boot scans the directory again".to_string(),
    ];
    if purges > 0 {
        lines.push(format!(
            "shutdown: {purges} purges sent while the boot scan ran have not reached the disk entries it had not indexed; with a shared tier their tombstones stay in force, and without one, send them again after the restart"
        ));
    }
    lines
}

/// Log a boot scan that outlasted the boot (issue #708): every
/// [`SCAN_PROGRESS_EVERY`] that it still runs, on stderr, and
/// what it indexed, through the request log, once it ends. A
/// thread of its own waits for it, so a scan stuck in the kernel
/// keeps no runtime worker.
fn watch_disk_scan(
    store: Arc<crate::storage::DiskStore>,
    log: RequestLog,
    dir: String,
    max_mb: usize,
) {
    let watch = move || {
        loop {
            let report = store.wait_scan(
                std::time::Instant::now() + SCAN_PROGRESS_EVERY,
                crate::storage::ScanPhase::ended,
            );
            match &report.phase {
                crate::storage::ScanPhase::Done => {
                    log.line(&disk_scan_done(&dir, max_mb, &report));
                    return;
                }
                crate::storage::ScanPhase::Failed(e) => {
                    stderr_line!("{}", disk_scan_failed(&dir, e));
                    return;
                }
                // The shutdown logs it.
                crate::storage::ScanPhase::Stopped => return,
                _ => stderr_line!("{}", disk_scan_running(&dir, &report)),
            }
        }
    };
    if let Err(e) = std::thread::Builder::new()
        .name("crabcrop-scan-watch".to_string())
        .spawn(watch)
    {
        stderr_line!("result storage: cannot watch the boot scan: {e}");
    }
}

/// Build the server state from a validated configuration
/// and its opened stores: every configured provider and
/// the loader, in the order boot has always built them,
/// each printing its line when it is configured. A
/// component that is configured but does not build (a
/// model that does not load, a tool that does not run) is
/// fatal here, not a surprise for the first request that
/// needs it.
fn build_state(config: &Config, stores: Stores) -> Result<AppState, ConfigError> {
    // AI models are configured, never downloaded, and preloaded
    // at boot: a model that is set but broken is a startup
    // error, not a surprise for the first request that uses it.
    let ai = build_ai_providers(&config.ai)?;

    // The overlay font follows the same rule as the models:
    // configured by path, loaded at boot, broken is fatal.
    let font: Option<Arc<dyn crate::text::TextRenderer>> = match &config.font_path {
        Some(path) => {
            let renderer = crate::text::FontRenderer::load(path).map_err(|e| {
                ConfigError::build(
                    Some("CRABCROP_FONT_PATH"),
                    format!("cannot load the overlay font: {e}"),
                )
            })?;
            boot_line!("overlay font loaded from {path}");
            Some(Arc::new(renderer))
        }
        None => None,
    };

    // The fallback image, the video tools, the PDF renderer,
    // and the signing identity follow the same boot rule as
    // the models: configured but broken is fatal here, not
    // at the first request that needs them.
    let fallback = build_fallback(config.fallback_image.as_deref())?;
    let video_encoder = build_video_encoder(&config.video)?;
    let frame_extractor = build_video_decoder(&config.video)?;
    let pdf_renderer = build_pdf_renderer(&config.pdf)?;
    let provenance_signer = build_provenance_signer(config.provenance.as_ref())?;
    if config.meta_enabled {
        boot_line!("meta mode: on");
    }
    if !config.client_hints {
        boot_line!("client hints: off");
    }
    if !config.explain_enabled {
        boot_line!("explain: off");
    }
    if config.purge_require_expiry {
        boot_line!("purges: expiring URLs only");
    }
    // The request log (issue #642): a queue and its writer
    // thread, or with `CRABCROP_LOG_SYNC` a line written
    // where it is logged.
    let request_log = if config.log_sync {
        boot_line!("request log: synchronous");
        RequestLog::inline()
    } else {
        RequestLog::to_stdout().map_err(|e| {
            ConfigError::build(
                None,
                format!("cannot start the request log's writer thread: {e}"),
            )
        })?
    };

    Ok(AppState {
        keyring: config.keyring.clone(),
        allow_unsafe: config.allow_unsafe,
        loader: Loader::new(
            config.fetch_cap_mb * 1024 * 1024,
            std::time::Duration::from_secs(config.fetch_timeout_secs),
        )
        .map_err(|e| ConfigError::build(None, format!("cannot build the loader: {e}")))?
        .with_policy(config.policy.clone())
        .with_sources(config.sources.clone())
        .with_source_budget(crate::loader::SourceBudget::new(
            usize::try_from(config.source_buffer_bytes).unwrap_or(usize::MAX),
        ))
        // Every replica that shares the secret marks its
        // fetches alike, and refuses the others' marked
        // requests (see `LoopMark`).
        .with_loop_mark(crate::loader::LoopMark::for_keyring(&config.keyring)),
        engine: Engine,
        process_timeout: std::time::Duration::from_secs(config.process_timeout_secs),
        metrics: Arc::new(Metrics::default()),
        request_log,
        metrics_token: config
            .metrics_token
            .as_ref()
            .map(|token| zeroize::Zeroizing::new(token.expose().to_string())),
        cache: Arc::new(Cache::new(config.cache_bytes)),
        providers: Arc::new(Providers {
            removebg: ai.removebg,
            upscale: ai.upscale,
            inpaint: ai.inpaint,
            segment: ai.segment,
            face: ai.face,
            tagger: ai.tagger,
            moderation: ai.moderation,
            embeddings: ai.embeddings,
            aesthetic: ai.aesthetic,
            ocr: ai.ocr,
            detect: ai.detect,
            detectors: ai.detectors,
            focal: ai.focal,
            font,
            video_encoder,
            frame_extractor,
            pdf_renderer,
            provenance_signer,
        }),
        tag_threshold: ai.tag_threshold,
        fallback,
        store: stores.disk,
        shared_store: stores.shared,
        upload: config.upload.clone(),
        meta_enabled: config.meta_enabled,
        ai_gate: Arc::new(crate::server::Gate::new(AI_GATE_PERMITS)),
        process_gate: Arc::new(crate::server::Gate::new(config.process_permits)),
        slow_gate: Arc::new(crate::server::Gate::new(config.slow_lane_permits)),
        decode_budget: crate::engine::DecodeBudget::new(config.decode_buffer_bytes),
        render_pool: crate::server::RenderPool::new(config.render_nice).unwrap_or_else(|e| {
            stderr_line!(
                "warning: cannot start the render threads ({e}); renders run at the server's own priority"
            );
            crate::server::RenderPool::shared()
        }),
        ssim_target: config.ssim_target,
        avif_speed: config.avif_speed,
        avif_tiles: config.avif_tiles,
        jxl_speed: config.jxl_speed,
        width_step: config.width_step,
        client_hints: config.client_hints,
        explain_enabled: config.explain_enabled,
        purge_require_expiry: config.purge_require_expiry,
        preserve_metadata: config.preserve_metadata,
        brand_color: config.brand_color,
        presets: config.presets.clone(),
        only_presets: config.only_presets,
        source_roots: config.source_roots.clone(),
        default_ops: config.default_ops.clone(),
        video_gate: Arc::new(crate::server::Gate::new(crate::video::GATE_PERMITS)),
        anim_gate: Arc::new(crate::server::Gate::new(ANIM_GATE_PERMITS)),
        probe_gate: Arc::new(crate::server::Gate::new(PROBE_GATE_PERMITS)),
        inflight: Arc::new(crate::server::Inflight::default()),
        purge_guard: Arc::new(crate::cache::PurgeGuard::new()),
        background: crate::server::Background::default(),
        config_fingerprint: config.config_fingerprint.clone(),
    })
}

/// Resolves at the next SIGTERM or Ctrl-C. The handlers
/// are installed when this is called, not when it is first
/// polled, so a signal that arrives in between still counts;
/// a signal from before the call does not.
#[cfg(unix)]
fn shutdown_signal() -> impl std::future::Future<Output = ()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt()).expect("install Ctrl-C handler");
    let mut terminate = signal(SignalKind::terminate()).expect("install SIGTERM handler");
    async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    }
}

/// SIGTERM or Ctrl-C, as for unix; only Ctrl-C elsewhere.
#[cfg(not(unix))]
fn shutdown_signal() -> impl std::future::Future<Output = ()> {
    async {
        tokio::signal::ctrl_c()
            .await
            .expect("install Ctrl-C handler");
    }
}

/// The rendering version: bumped deliberately in any
/// release that changes rendered output for the same
/// inputs under the same configuration, so an upgraded
/// server starts a fresh cache epoch instead of serving
/// the previous build's renders from the persistent
/// tiers. Configuration alone cannot express that
/// change, so it travels as its own fingerprint
/// component. `scripts/check_rendering_version.py`
/// fails the gate when an upgrade corpus golden was
/// re-baselined since the last release tag and this
/// value did not move (issue #412).
///
/// 2: the first release after 0.9.10, which changes
/// output for existing URLs (sharpen edge replication
/// #378, keep_profile converting to sRGB for formats
/// that cannot carry a profile #374, animation kept
/// under format negotiation #370, one smart crop
/// window per animated render #376, detection memos
/// dropped after geometric steps #373).
///
/// 3: the first release after 0.9.11, which changes output
/// for existing URLs (interlaced PNG output from a 16-bit
/// source writes its samples big-endian instead of
/// byte-swapped #464; focal forms carried through the
/// geometry between their segment and the crop, and one
/// trim window for every frame of an animation #465; a
/// step that works out a size past 16383 px on an axis,
/// such as `16383x1/0x2`, refused instead of rendered
/// #521).
///
/// 4: the first release after 0.10.0, which changes output
/// for existing URLs (an output left past 16383 px on an
/// axis, such as a 16384 px source with no sizing step,
/// refused instead of rendered, a 16383 px video side
/// cropped to 16382 instead of padded to 16384, and PDF
/// pages near the raster cap rendered one DPI lower #528; a
/// `DPR` or `Sec-CH-DPR` client hint past 1 that took a
/// 16384 px source side through unchanged steps down to a
/// factor whose output fits 16383 px, so `8192x1` on a
/// 16384x2 source with `DPR: 2` serves 12288x2 instead of
/// 16384x2 #529; JPEG XL output written by the jixel 0.5.5
/// encoder, whose files run 11 to 19 percent smaller at
/// slightly lower fidelity than 0.5.2 at the same quality
/// setting, PR #493; `upscale` and `remove_region` on a
/// 16-bit or float source keep its alpha and its depth
/// instead of serving opaque 8-bit RGB, which showed the
/// color stored under transparent pixels #551; SVG sources
/// whose reference fan-out (an id carried by many elements,
/// an `inherit`, `context-*`, or `<use>` value list, or a
/// memoized subtree reached from many sites) or whose
/// stylesheet matching made the in-process pre-parse bound
/// take time more than linear in the document, which usvg
/// would render but are now refused with `502` instead, so
/// the bound stays within the linear work its documentation
/// promises; a PDF page whose crop box is smaller than its
/// media box rendered as its crop box, the size the probe
/// measures, instead of its media box; and a PDF page too
/// large to fit the raster limits at 1 dpi refused instead
/// of rendered past them).
///
/// 5: the first release after 0.10.1, which changes output
/// for existing URLs (a signed output records every image
/// source as its parent ingredient, a container JPEG XL, a
/// HEIF whose major brand is not `heic` or `heix`, and an
/// SVG, TIFF, BMP or ICO source included, instead of
/// starting a fresh chain #564, PR #581, and no longer
/// carries the source's C2PA manifest store, its parent
/// ingredient naming only the source's format and the
/// status codes its store validated with #610, PR #621; a
/// `Save-Data` request for a URL whose per-format
/// `quality(...)` list names no value for the output
/// format, such as `format(webp):quality(jpeg:90)`, encoded
/// at the format's default quality instead of the stepped
/// 70, which the release before could also store as the
/// URL's plain entry #569, PR #618; a `file://` source path
/// with a `..` segment answered `404` even where it stays
/// inside the file root, PR #620; an SVG source draws
/// nothing for an image reference that points outside the
/// document, PR #623; `frame:` refused with `502` on a
/// video stream in a codec off the decoder list (WMV and
/// VC-1, Sorenson H.263 and VP6 in FLV, Microsoft MPEG-4,
/// lossless, raw and screen-capture codecs) #605, on a
/// video with any stream past the decode budget, displayed
/// or coded, and where the decode needs more than the
/// extractor's 3 GiB address-space cap, 8 GiB before; a PDF
/// page drawn without an embedded image whose decode needs
/// more than the PDF tools' 3 GiB cap, a page whose own
/// surfaces need more refused with `502`, and every page of
/// a document that stores a JPEG 2000 image past that cap
/// refused with `502`, PR #624; and an animated GIF whose
/// frames pass the 100 million pixel budget once each
/// counts at its declared size where that is larger than
/// the canvas, a HEIC/HEIF source whose item graph takes
/// too much work to walk or would hold more than 128 MiB,
/// or whose `altr` alternative's gain map fails the checks
/// run before a decode, and a JPEG XL source with a frame
/// holding more pixels than the decode budget allows a
/// whole image, all of which rendered before and are now
/// refused with `502`, PR #623).
///
/// 6: the first release after 0.11.0, which changes output
/// for existing URLs (WebM output written with bitexact
/// muxing: the Matroska muxer writes track UID 1 and the
/// generic `Lavf` and `Lavc` tags instead of a random
/// track UID and the encoder build's own tags, so WebM
/// bytes change once and then repeat render for render on
/// one encoder build #567, PR #585; MP4 output written
/// with bitexact muxing, so no tag names the FFmpeg build's
/// version, and with x264 held to 6 threads, so MP4 bytes
/// change once and then repeat on every replica of one
/// encoder build, whatever its core count #612, #626; and
/// under `CRABCROP_METADATA=preserve`, JPEG and PNG output
/// whose source EXIF or Photoshop segment holds a
/// thumbnail or another part preserve now removes, or a
/// size tag, now copied without those parts and with the
/// output's size #611).
///
/// 7: the first release after 0.12.0, which changes output
/// for existing URLs (a JPEG source whose first operation
/// is a resize to a third of its size or less decoded at a
/// half, a quarter or an eighth of it before that resize,
/// so those renders' pixels change #653; JPEG output
/// written by libjpeg-turbo
/// instead of the jpeg-encoder crate, so every JPEG's
/// bytes change: at the same quality the quantization
/// tables are the same, chroma is averaged where it is
/// subsampled instead of one sample kept and the rest
/// dropped, progressive files carry Huffman tables built
/// from the image, and `quality(auto)` settles on a lower
/// quality and a smaller file for the same target #668;
/// AVIF output written in four tiles on every host, where
/// the tile count was the host's core count, so AVIF bytes
/// change on a host with another core count and then
/// repeat on every replica of one build #671; an 8-bit
/// source whose embedded profile is sRGB in effect, as the
/// sRGB profiles cameras, phones and editors write are,
/// keeps the pixels it decodes to instead of going through
/// a conversion to sRGB that moved some of them by one
/// level of rounding, so a render of such a source can
/// differ from the release before by that level, carried
/// through its operations and its encoder #662;
/// JPEG XL output written by jixel 0.5.7 where 0.5.5
/// wrote it: the small frames with an alpha channel that
/// 0.5.5 failed on are encoded, a few other small frames
/// with alpha get other bytes at the default speed tier,
/// and every JPEG XL output does at
/// `CRABCROP_JXL_SPEED=fast` and slower #670; JPEG XL
/// output with an alpha channel under quality 15 of a
/// frame of up to 4096 pixels (64x64), whose alpha is
/// coded as at quality 15 instead of as lossily as the
/// quality asks, which could leave a frame that small fully
/// transparent #696; and `quality(auto)` JPEG and JPEG XL
/// output too large for its pick to be verified, now
/// encoded once at the first pick instead of at the quality
/// the search ended on).
///
/// 8: the first release after 0.13.1, which changes output
/// for existing URLs (an aspect crop of a source that is not
/// 8-bit RGBA, which keeps the source's layout and depth
/// where it was cut to 8-bit RGBA: an opaque source's crop
/// has no alpha channel, so its PNG and JPEG XL bytes
/// change, a gray source's crop stays gray, and a
/// 16-bit or float source's crop is resized at its own
/// depth; the redaction filters, `blur_region`,
/// `pixelate_region`, `blurfaces`, `pixelatefaces`,
/// `blurclass`, `pixelateclass` and `recolorclass`, which
/// keep the image's layout and depth in the same way, a
/// gray image recolored becoming RGB; a watermark or overlay
/// that lands off the canvas, which leaves the base in its
/// own layout; `quality(auto)` JPEG output with a `fill`,
/// whose quality is picked and scored against the image
/// flattened over the fill; `sharpen` past 255, which
/// sharpens as 255 does; `huerotate` past -359 to 359, which
/// turns by its remainder modulo 360; `blur_region` and
/// `blurclass` boxes of more than 240 px on their shorter
/// side, which blur at an eighth of it where the sigma
/// stopped at 30; video output of a smart crop, whose frames
/// are all cut from the window the first frame decided;
/// class redaction with a segmentation model and more than
/// 64 detections in a request, which redacts the detections
/// past the 64th by their boxes; and a progressive JPEG
/// source with restart intervals, or with a damaged first
/// scan the full-size decoder refuses, whose first operation
/// is a resize to a third of its size or less, which
/// decodes at full size again, #713).
///
/// 9: a batch of output-changing performance improvements
/// (baseline JPEG output now carries optimized Huffman tables
/// built from the image instead of libjpeg's standard ones, so
/// every baseline JPEG's bytes shrink by about 9% for the same
/// decoded pixels #793; `contrast(0)` is now the exact identity
/// where its table dropped the values 1 to 63 one level, so a
/// render that applies `contrast(0)` changes #815; a JPEG source
/// whose first operation is a crop to a fixed alignment (the
/// center, an edge or a corner) is decoded at reduced scale
/// before the crop, the smallest frame that still leaves the
/// crop window at least one and a half times its target on both
/// axes, so those renders' pixels change #785; and a 16-bit
/// source bound for an output this pipeline writes only at 8
/// bits is narrowed to 8 bits before it is resampled, so a
/// resized render of such a source moves by at most one level a
/// sample on about a tenth of the frame #814).
///
/// 10: the first release after 0.16.0, which changes output
/// for existing URLs (PNG output deflated through flate2,
/// whose backend is now zlib-rs: the image data of a
/// `palette` PNG, the `iCCP` chunk of a `keep_profile` PNG
/// and a compressed XMP `iTXt` chunk come out as other
/// deflate streams that inflate to the same data, #852; and
/// SVG sources drawn by resvg 0.50, which fits a pattern
/// tile that lands at a fraction of a pixel to its rounded
/// size, reads a `feDisplacementMap` map unpremultiplied,
/// resolves `currentColor` in `flood-color` and `color` to
/// the inherited color, applies a `<style>` whose `type` is
/// empty or `text/css` in any letter case, reads a style
/// sheet in an embedded SVG image past a comment inside it,
/// leaves an empty group out of its parent's bounding box,
/// measures filter primitive subregions in
/// `objectBoundingBox` units against the element, and draws
/// a `textPath` whose `path` attribute holds its path, so
/// renders of an SVG that uses any of these change, #852;
/// a JPEG whose only EXIF segment comes after its first
/// scan, which now renders as stored, #788; a JPEG whose
/// ICC profile, or under `preserve` whose metadata, sits
/// behind fill bytes, stray bytes or a stuffed zero between
/// its segments, which now has them read, and a JPEG with
/// several EXIF segments under `preserve`, which now has its
/// first one copied, #855; an 8-bit RGB source with a
/// profile that converts (Display P3, Adobe RGB and the like)
/// whose first operation, a resize, a `fit-in`, a crop to a
/// fixed alignment or a `crop-rect` fused with its resize,
/// leaves fewer pixels than it has, which is now converted to
/// sRGB after that resample instead of before it, so its
/// pixels change, #813; a source whose EXIF stores its
/// orientation other than as one `SHORT`, or starts its main
/// directory inside its header, whose copied orientation
/// under `preserve` now says 1, and a JPEG whose EXIF stores
/// it other than as one `SHORT`, or that kamadak-exif does
/// not read whole, whose reduced-scale decode now goes by the
/// orientation the decode turns by, #859; a blurred `pad`
/// of a gray, 16-bit or float image whose resample frame
/// passes the output byte limit, which rendered and is now
/// refused, #834; and a source whose EXIF names more than 64
/// directories, or more than 65,535 entries between them,
/// which now renders as stored, #865).
const RENDERING_VERSION: u32 = 10;

/// Fingerprint the configuration that shapes rendered
/// output (audit R2-08): the rendering version, the
/// metadata policy, the quality tuning knobs, the AVIF
/// tile count, the width-hint step, the tools'
/// address-space caps that are not at their defaults, the
/// AI behavior thresholds, and the file-based inputs whose
/// contents change results (the AI models, the CLIP set,
/// the overlay font, the video and PDF tools, the detector
/// declarations and the models they name), plus the brand
/// color, whose value shapes studio composites. A file
/// input is identified by a digest of its contents, never
/// by its path alone: replacing a model or a font in
/// place at the same path must start a fresh epoch, and
/// the same contents under a new path must not. The
/// fingerprint is embedded in every cache key (see
/// `cache_key_for` in `server/request.rs`), so a restart under
/// changed settings starts a fresh cache epoch instead of
/// serving the old settings' renders from the persistent
/// tiers. Settings that are already visible in the key
/// (presets, default ops: both change the canonical form)
/// are deliberately excluded, and so is the fallback
/// image, whose responses are never cached.
///
/// Resolved through `get` (a name to value lookup, so
/// tests can drive it without the process environment).
/// An unreadable file contributes a marker in place of
/// its digest: boot fails on it later, in the matching
/// builder, with the precise error. The one file never
/// read here is the C2PA signing key: it is named, like
/// any other setting, because its identity is bound to
/// the certificate chain, which is hashed by content (a
/// rotated key pairs with a rotated certificate, and a
/// mismatched pair fails the signer build).
fn config_fingerprint(
    get: impl Fn(&str) -> Option<String>,
    preserve_metadata: bool,
    ssim_target: f64,
    avif_speed: u8,
    avif_tiles: crate::engine::AvifTiles,
    jxl_speed: jixel::Speed,
    width_step: u32,
) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    let mut part = |label: &str, value: &str| {
        hasher.update(label.as_bytes());
        hasher.update(b"=");
        hasher.update(value.as_bytes());
        hasher.update(b"\n");
    };
    part("rendering_version", &RENDERING_VERSION.to_string());
    part(
        "preserve_metadata",
        if preserve_metadata { "1" } else { "0" },
    );
    part("ssim_target", &ssim_target.to_string());
    part("avif_speed", &avif_speed.to_string());
    // The AVIF tile count (issue #688), only when it is not
    // the default four, which every AVIF was written in
    // before the count was a setting: the default
    // configuration keeps the fingerprint it had, and with
    // it its cache epoch.
    if avif_tiles != crate::engine::AvifTiles::default() {
        part("avif_tiles", &avif_tiles.count().to_string());
    }
    part("jxl_speed", &format!("{jxl_speed:?}"));
    part("width_step", &width_step.to_string());
    // The tools' address-space caps (issue #738), each only
    // when it is not its default, so a configuration that
    // leaves them alone keeps the fingerprint it had. What a
    // tool returns can depend on its cap, not only whether it
    // fails: the PDF renderer leaves out of the page an image
    // it cannot decode under the cap.
    for (name, default) in [
        (
            "CRABCROP_VIDEO_ENCODER_ADDRESS_SPACE_MAX_MB",
            crate::video::DEFAULT_ENCODER_ADDRESS_SPACE,
        ),
        (
            "CRABCROP_VIDEO_DECODER_ADDRESS_SPACE_MAX_MB",
            crate::frames::DEFAULT_DECODER_ADDRESS_SPACE,
        ),
        (
            "CRABCROP_PDF_RENDERER_ADDRESS_SPACE_MAX_MB",
            crate::pdf::DEFAULT_RENDERER_ADDRESS_SPACE,
        ),
        (
            "CRABCROP_SVG_WORKER_ADDRESS_SPACE_MAX_MB",
            crate::svg::DEFAULT_WORKER_ADDRESS_SPACE,
        ),
    ] {
        if let Some(cap) = changed_cap(&get, name, default) {
            part(name, &cap);
        }
    }
    // The AI behavior thresholds, at their effective
    // values (the builders' defaults when unset): both
    // gate what detection and tagging report, and
    // detection drives redaction in rendered output.
    part(
        "detect_threshold",
        &effective_threshold(&get, "CRABCROP_DETECT_THRESHOLD", 0.5),
    );
    part(
        "clip_threshold",
        &effective_threshold(&get, "CRABCROP_CLIP_THRESHOLD", 0.05),
    );
    // Settings whose identity is the configured string
    // itself: the brand color, the OCR language, the
    // timestamp authority, and the C2PA key, which is
    // named but never read (see the note above).
    for name in [
        "CRABCROP_BRAND_COLOR",
        "CRABCROP_OCR_LANGUAGE",
        "CRABCROP_C2PA_TSA_URL",
        "CRABCROP_C2PA_KEY",
    ] {
        if let Some(value) = get(name).filter(|v| !v.is_empty()) {
            part(name, &value);
        }
    }
    // File-based inputs, each identified by the digest
    // of its contents.
    for name in [
        "CRABCROP_REMOVEBG_MODEL",
        "CRABCROP_UPSCALE_MODEL",
        "CRABCROP_INPAINT_MODEL",
        "CRABCROP_SEGMENT_ENCODER_MODEL",
        "CRABCROP_SEGMENT_DECODER_MODEL",
        "CRABCROP_FACE_MODEL",
        "CRABCROP_DETECT_MODEL",
        "CRABCROP_DETECT_LABELS",
        "CRABCROP_CLIP_IMAGE_MODEL",
        "CRABCROP_CLIP_TEXT_MODEL",
        "CRABCROP_CLIP_TOKENIZER",
        "CRABCROP_CLIP_LABELS",
        "CRABCROP_MODERATION_MODEL",
        "CRABCROP_MODERATION_LABELS",
        "CRABCROP_AESTHETIC_HEAD",
        "CRABCROP_OCR_DETECT_MODEL",
        "CRABCROP_OCR_RECOGNIZE_MODEL",
        "CRABCROP_OCR_DICT",
        "CRABCROP_FONT_PATH",
        "CRABCROP_VIDEO_ENCODER",
        "CRABCROP_VIDEO_DECODER",
        "CRABCROP_PDF_RENDERER",
        "CRABCROP_C2PA_CERT",
    ] {
        if let Some(path) = get(name).filter(|v| !v.is_empty()) {
            part(name, &content_identity(&path));
        }
    }
    if let Some(path) = get("CRABCROP_DETECTORS_FILE").filter(|v| !v.is_empty()) {
        // The declarations file is small and is read
        // whole at boot anyway (it is capped), so its
        // digest comes from the same read that names the
        // further files to identify: each declared
        // detector's model and labels file, whose
        // contents shape output exactly like the models
        // configured directly above. An unparseable file
        // contributes its own digest only: boot fails on
        // it later, in the detector build, with the
        // precise error.
        match std::fs::read(&path) {
            Ok(bytes) => {
                part(
                    "CRABCROP_DETECTORS_FILE",
                    &sha2::Sha256::digest(&bytes)
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>(),
                );
                if let Ok(text) = std::str::from_utf8(&bytes)
                    && let Ok(decls) = parse_detector_declarations(text)
                {
                    for decl in &decls {
                        part(
                            &format!("CRABCROP_DETECTORS_FILE:{}:model", decl.name),
                            &content_identity(&decl.model),
                        );
                        if let Some(LabelsDecl::Path(labels)) = &decl.labels {
                            part(
                                &format!("CRABCROP_DETECTORS_FILE:{}:labels", decl.name),
                                &content_identity(labels),
                            );
                        }
                    }
                }
            }
            Err(_) => part("CRABCROP_DETECTORS_FILE", &format!("unreadable:{path}")),
        }
    }
    let digest = hasher.finalize();
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// A tool's address-space cap for the fingerprint (issue
/// #738): its value in megabytes when it is set to anything
/// but `default` (in bytes), `None` when it is unset or the
/// default. A value that does not parse contributes its raw
/// text: boot fails on it later, in the configuration.
fn changed_cap(get: impl Fn(&str) -> Option<String>, name: &str, default: u64) -> Option<String> {
    let value = get(name)?;
    match value.parse::<u64>() {
        Ok(mb) if mb == default >> 20 => None,
        Ok(mb) => Some(mb.to_string()),
        Err(_) => Some(value),
    }
}

/// The fingerprint identity of one file-based input: the
/// hex digest of its contents, streamed through the
/// hasher so a model file is never held in memory just
/// to be identified. An unreadable file degrades to a
/// marker carrying its path (see `config_fingerprint`).
fn content_identity(path: &str) -> String {
    use sha2::Digest;
    let digest = (|| {
        let mut file = std::fs::File::open(path).ok()?;
        let mut hasher = sha2::Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = std::io::Read::read(&mut file, &mut buffer).ok()?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Some(
            hasher
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
        )
    })();
    digest.unwrap_or_else(|| format!("unreadable:{path}"))
}

/// The effective value of an AI behavior threshold for
/// the fingerprint: the parsed value when one is
/// configured, the builder's default otherwise, formatted
/// the same either way, so setting a threshold to its
/// default changes nothing. An unparseable or
/// out-of-range value contributes its raw text: boot
/// fails on it later, in the matching builder, with the
/// precise error.
fn effective_threshold(get: &impl Fn(&str) -> Option<String>, name: &str, default: f32) -> String {
    match get(name).filter(|v| !v.is_empty()) {
        Some(raw) => match raw.parse::<f32>() {
            Ok(value) if (0.0..=1.0).contains(&value) => value.to_string(),
            _ => raw,
        },
        None => default.to_string(),
    }
}

/// The AI provider set built at boot. Every provider is
/// configured by path and preloaded; a set but unloadable
/// model is a startup error. `tag_threshold` travels with
/// the tag provider (0.05 when annotation is off) because
/// it is applied where the meta annotation is composed.
struct AiProviders {
    removebg: Option<Arc<dyn crate::ai::MaskProvider>>,
    upscale: Option<Arc<dyn crate::ai::UpscaleProvider>>,
    inpaint: Option<Arc<dyn crate::ai::InpaintProvider>>,
    segment: Option<Arc<dyn crate::ai::SegmentProvider>>,
    face: Option<Arc<dyn crate::ai::FaceProvider>>,
    tagger: Option<Arc<dyn crate::ai::TagProvider>>,
    tag_threshold: f32,
    moderation: Option<Arc<dyn crate::ai::ModerationProvider>>,
    embeddings: Option<Arc<dyn crate::ai::EmbeddingProvider>>,
    aesthetic: Option<Arc<crate::ai::AestheticHead>>,
    ocr: Option<Arc<dyn crate::ai::OcrProvider>>,
    detect: Option<Arc<dyn crate::ai::DetectionProvider>>,
    detectors: Vec<server::NamedDetector>,
    focal: Option<Arc<dyn crate::ai::FocalProvider>>,
}

/// Load every configured AI provider. `Config::from_env`
/// has checked the settings, so what can fail here is a
/// file that does not load.
fn build_ai_providers(config: &AiConfig) -> Result<AiProviders, ConfigError> {
    let ort_dylib = config.ort_dylib.as_deref();
    let removebg: Option<Arc<dyn crate::ai::MaskProvider>> = match &config.removebg_model {
        Some(path) => {
            let provider = crate::ai::OnnxMaskProvider::load(ort_dylib, path).map_err(|e| {
                ConfigError::build(
                    Some("CRABCROP_REMOVEBG_MODEL"),
                    format!("cannot load the background-removal model: {e}"),
                )
            })?;
            boot_line!("background removal model loaded from {path}");
            Some(Arc::new(provider))
        }
        None => None,
    };
    let upscale: Option<Arc<dyn crate::ai::UpscaleProvider>> = match &config.upscale_model {
        Some(path) => {
            let provider = crate::ai::OnnxUpscaleProvider::load(ort_dylib, path).map_err(|e| {
                ConfigError::build(
                    Some("CRABCROP_UPSCALE_MODEL"),
                    format!("cannot load the upscale model: {e}"),
                )
            })?;
            boot_line!(
                "upscale model loaded from {path} (native factor {}x)",
                provider.factor()
            );
            Some(Arc::new(provider))
        }
        None => None,
    };
    let inpaint: Option<Arc<dyn crate::ai::InpaintProvider>> = match &config.inpaint_model {
        Some(path) => {
            let provider = crate::ai::OnnxInpaintProvider::load(ort_dylib, path).map_err(|e| {
                ConfigError::build(
                    Some("CRABCROP_INPAINT_MODEL"),
                    format!("cannot load the inpainting model: {e}"),
                )
            })?;
            boot_line!("inpainting model loaded from {path}");
            Some(Arc::new(provider))
        }
        None => None,
    };
    let segment = build_segment(ort_dylib, config.segment.as_ref())?;
    let clip = build_clip(ort_dylib, config.clip.as_ref(), config.moderation.as_ref())?;
    let (tagger, tag_threshold, embeddings, clip_moderation) = match clip {
        Some(setup) => (
            Some(setup.tagger),
            setup.threshold,
            Some(setup.embeddings),
            setup.moderation,
        ),
        None => (None, 0.05, None, None),
    };
    let moderation = match &config.moderation {
        Some(ModerationConfig::Model { model, labels }) => {
            Some(build_moderation(ort_dylib, model, labels.as_deref())?)
        }
        // Built with the tags, over the same load of the CLIP
        // models (issue #736).
        Some(ModerationConfig::ClipPrompts { .. }) => clip_moderation,
        None => None,
    };
    let aesthetic = build_aesthetic(config.aesthetic_head.as_deref())?;
    let ocr = build_ocr(ort_dylib, config.ocr.as_ref())?;
    let detect = build_detector(ort_dylib, config.detect.as_ref())?;
    let declared = build_declared_detectors(ort_dylib, &config.detectors)?;
    let face: Option<Arc<dyn crate::ai::FaceProvider>> = match &config.face_model {
        Some(path) => {
            let provider = crate::ai::OnnxFaceProvider::load(ort_dylib, path).map_err(|e| {
                ConfigError::build(
                    Some("CRABCROP_FACE_MODEL"),
                    format!("cannot load the face detection model: {e}"),
                )
            })?;
            boot_line!("face detection model loaded from {path}");
            Some(Arc::new(provider))
        }
        None => None,
    };
    Ok(AiProviders {
        removebg,
        upscale,
        inpaint,
        segment,
        face,
        tagger,
        tag_threshold,
        moderation,
        embeddings,
        aesthetic,
        ocr,
        detect,
        detectors: declared.boxes,
        focal: declared.focal,
    })
}

/// The fallback image (`CRABCROP_FALLBACK_IMAGE`): an
/// http(s) value is fetched per fallback event through the
/// loader; anything else is a local path read once now,
/// broken is fatal like the rest of the boot config. The
/// local bytes are not decoded here: decode happens per
/// fallback event, through the same operations as a normal
/// source.
fn build_fallback(value: Option<&str>) -> Result<Option<server::Fallback>, ConfigError> {
    match value {
        Some(v) => {
            if v.starts_with("http://") || v.starts_with("https://") {
                boot_line!("fallback image will be fetched from {v}");
                Ok(Some(server::Fallback::Url(v.to_string())))
            } else {
                let bytes = std::fs::read(v).map_err(|e| {
                    ConfigError::build(
                        Some("CRABCROP_FALLBACK_IMAGE"),
                        format!("cannot read the fallback image {v}: {e}"),
                    )
                })?;
                boot_line!("fallback image loaded from {v} ({} bytes)", bytes.len());
                Ok(Some(server::Fallback::Bytes(Arc::new(bytes))))
            }
        }
        None => Ok(None),
    }
}

/// The video encoder (issue #162): an operator-supplied
/// program, validated now, so a configured but unusable
/// path is a boot error rather than a surprise at the
/// first video request.
fn build_video_encoder(
    config: &VideoConfig,
) -> Result<Option<Arc<crate::video::VideoEncoder>>, ConfigError> {
    match &config.encoder {
        Some(path) => {
            let encoder = crate::video::VideoEncoder::new(
                path.clone(),
                std::time::Duration::from_secs(config.timeout_secs),
                config.max_bytes,
            )
            .map_err(|e| {
                ConfigError::build(
                    Some("CRABCROP_VIDEO_ENCODER"),
                    format!("cannot use CRABCROP_VIDEO_ENCODER ({path}): {e}"),
                )
            })?
            .with_address_space(config.encoder_address_space);
            boot_line!(
                "video encoder: {path} (timeout {}s, output cap {} MB{})",
                config.timeout_secs,
                config.max_mb,
                address_space_note(
                    config.encoder_address_space,
                    crate::video::DEFAULT_ENCODER_ADDRESS_SPACE
                )
            );
            Ok(Some(Arc::new(encoder)))
        }
        None => Ok(None),
    }
}

/// Build the video frame extractor (issue #214) from
/// `CRABCROP_VIDEO_DECODER`: the source-side counterpart
/// of the encoder. Same boot rule: a set path that is
/// not a usable executable is fatal here, not on the
/// first `frame:` request. The timeout is the shared
/// video tool budget.
fn build_video_decoder(
    config: &VideoConfig,
) -> Result<Option<Arc<crate::frames::VideoFrameExtractor>>, ConfigError> {
    match &config.decoder {
        Some(path) => {
            let extractor = crate::frames::VideoFrameExtractor::new(
                std::path::PathBuf::from(path),
                std::time::Duration::from_secs(config.timeout_secs),
            )
            .map_err(|e| {
                ConfigError::build(
                    Some("CRABCROP_VIDEO_DECODER"),
                    format!("cannot use CRABCROP_VIDEO_DECODER ({path}): {e}"),
                )
            })?
            .with_address_space(config.decoder_address_space);
            boot_line!(
                "video decoder: {path} (timeout {}s{})",
                config.timeout_secs,
                address_space_note(
                    config.decoder_address_space,
                    crate::frames::DEFAULT_DECODER_ADDRESS_SPACE
                )
            );
            Ok(Some(Arc::new(extractor)))
        }
        None => Ok(None),
    }
}

/// What a tool's boot line says of its address-space cap
/// (issue #738): nothing at the default, so a server that
/// sets no cap prints the line it always has, and the cap in
/// megabytes otherwise.
fn address_space_note(cap: u64, default: u64) -> String {
    if cap == default {
        String::new()
    } else {
        format!(", address space {} MB", cap >> 20)
    }
}

/// Build the C2PA output signer (issue #173) from the
/// configured identity. The identity is proven at boot by
/// a sign-and-verify round trip (see
/// `ProvenanceSigner::from_pem`): a broken identity is
/// fatal here, not at the first signed request.
fn build_provenance_signer(
    config: Option<&ProvenanceConfig>,
) -> Result<Option<Arc<crate::provenance::ProvenanceSigner>>, ConfigError> {
    let Some(config) = config else {
        return Ok(None);
    };
    let signer = crate::provenance::ProvenanceSigner::from_files(
        &config.cert,
        &config.key,
        config.tsa.clone(),
    )
    .map_err(|e| {
        ConfigError::build(
            Some("CRABCROP_C2PA_CERT"),
            format!("cannot use the C2PA signing identity: {e}"),
        )
    })?;
    let (line, warning) = provenance_boot_lines(&signer.name, signer.alg(), &config.cert);
    boot_line!("{line}");
    if let Some(warning) = warning {
        stderr_line!("warning: {warning}");
    }
    Ok(Some(Arc::new(signer)))
}

/// What boot prints for the signing identity (issue #600):
/// the line that names the signer, the algorithm its key
/// settled on and the certificate, and a warning for an RSA
/// key. c2pa signs with the rsa crate, which has a timing
/// side channel (RUSTSEC-2023-0071), and its PSS signer does
/// not blind the private-key operation. With an RSA key that
/// operation runs on every signed output. The fixed rsa 0.10
/// is not one c2pa can use yet (see `.cargo/audit.toml`), so
/// RSA keys still work, with the warning.
fn provenance_boot_lines(
    name: &str,
    alg: c2pa::SigningAlg,
    cert: &str,
) -> (String, Option<String>) {
    use c2pa::SigningAlg;
    let alg_name = match alg {
        SigningAlg::Ed25519 => "Ed25519".to_string(),
        other => other.to_string().to_uppercase(),
    };
    let line = format!("C2PA provenance signing: {name} ({alg_name}, certificate {cert})");
    let rsa = matches!(
        alg,
        SigningAlg::Ps256 | SigningAlg::Ps384 | SigningAlg::Ps512
    );
    let warning = rsa.then(|| {
        format!(
            "the C2PA signing key is an RSA key ({alg_name}). Every signed output runs an \
             RSA private-key operation in the rsa crate, which has a timing side channel \
             (RUSTSEC-2023-0071) and no fixed release c2pa can use yet. Use an ECDSA P-256 \
             or Ed25519 key instead (see docs/configuration.md)"
        )
    });
    (line, warning)
}

/// Build the PDF renderer (issue #215) from
/// `CRABCROP_PDF_RENDERER`: the document-side
/// counterpart of the frame extractor. Same boot rule:
/// a set path that is not a usable renderer, or one
/// whose `pdfinfo` sibling is missing, is fatal here,
/// not on the first `page:` request. So is a pair that
/// runs but cannot render a page (issue #715): the boot
/// renders a one-page document through both programs, as
/// the C2PA identity signs one image. It renders under the
/// configured address-space cap, so a cap the pair cannot
/// work in stops the boot too, and the error names the
/// cap's variable when it is not the default (issue #738).
fn build_pdf_renderer(
    config: &PdfConfig,
) -> Result<Option<Arc<crate::pdf::PdfRenderer>>, ConfigError> {
    match &config.renderer {
        Some(path) => {
            let unusable = |e: crate::pdf::PdfError| {
                ConfigError::build(
                    Some("CRABCROP_PDF_RENDERER"),
                    format!("cannot use CRABCROP_PDF_RENDERER ({path}): {e}"),
                )
            };
            let renderer = crate::pdf::PdfRenderer::new(
                std::path::PathBuf::from(path),
                std::time::Duration::from_secs(config.timeout_secs),
            )
            .map_err(unusable)?
            .with_address_space(config.renderer_address_space);
            let cap_mb = config.renderer_address_space >> 20;
            renderer.self_test().map_err(|e| {
                if config.renderer_address_space == crate::pdf::DEFAULT_RENDERER_ADDRESS_SPACE {
                    return unusable(e);
                }
                ConfigError::build(
                    Some("CRABCROP_PDF_RENDERER"),
                    format!(
                        "cannot use CRABCROP_PDF_RENDERER ({path}) under the {cap_mb} MB \
                         address-space cap CRABCROP_PDF_RENDERER_ADDRESS_SPACE_MAX_MB sets: {e}"
                    ),
                )
            })?;
            boot_line!(
                "PDF renderer: {path} (timeout {}s{})",
                config.timeout_secs,
                address_space_note(
                    config.renderer_address_space,
                    crate::pdf::DEFAULT_RENDERER_ADDRESS_SPACE
                )
            );
            Ok(Some(Arc::new(renderer)))
        }
        None => Ok(None),
    }
}

/// Build the segment provider (issue #175) from the
/// encoder and prompt decoder pair, preloaded like every
/// other model.
fn build_segment(
    ort_dylib: Option<&str>,
    config: Option<&SegmentConfig>,
) -> Result<Option<Arc<dyn crate::ai::SegmentProvider>>, ConfigError> {
    let Some(SegmentConfig { encoder, decoder }) = config else {
        return Ok(None);
    };
    let provider =
        crate::ai::OnnxSegmentProvider::load(ort_dylib, encoder, decoder).map_err(|e| {
            ConfigError::build(
                Some("CRABCROP_SEGMENT_ENCODER_MODEL"),
                format!("cannot load the segment model pair: {e}"),
            )
        })?;
    boot_line!("segment models loaded from {encoder} (encoder) and {decoder} (decoder)");
    Ok(Some(Arc::new(provider)))
}

/// Build the detection provider, when
/// `CRABCROP_DETECT_MODEL` is set: preloaded like every
/// other model, broken configuration fatal. The label file
/// is only a fallback for exports that carry no
/// class-names metadata.
fn build_detector(
    ort_dylib: Option<&str>,
    config: Option<&DetectConfig>,
) -> Result<Option<Arc<dyn crate::ai::DetectionProvider>>, ConfigError> {
    let Some(config) = config else {
        return Ok(None);
    };
    let provider = crate::ai::OnnxDetectionProvider::load(
        ort_dylib,
        &config.model,
        config.labels.as_deref(),
        config.threshold,
    )
    .map_err(|e| {
        ConfigError::build(
            Some("CRABCROP_DETECT_MODEL"),
            format!("cannot load the detection model: {e}"),
        )
    })?;
    boot_line!(
        "detection model loaded from {} ({} classes, threshold {})",
        config.model,
        crate::ai::DetectionProvider::describe(&provider).len(),
        config.threshold
    );
    Ok(Some(Arc::new(provider)))
}

/// The declared detectors, built: every `boxes` provider
/// in declaration order, and the one active focal
/// provider (the first `focal` declaration).
struct DeclaredDetectors {
    boxes: Vec<server::NamedDetector>,
    focal: Option<Arc<dyn crate::ai::FocalProvider>>,
}

/// Build the detectors `CRABCROP_DETECTORS_FILE` declares
/// (issue #166). Each declaration is loaded and probed
/// against its built-in contract here, exactly like the
/// configured models, and any failure is a startup error
/// naming the declaration. Additional `focal` declarations
/// are loaded and probed the same way, then stand by: only
/// the first feeds smart crops.
fn build_declared_detectors(
    ort_dylib: Option<&str>,
    declarations: &[DetectorDeclaration],
) -> Result<DeclaredDetectors, ConfigError> {
    let failed = |reason: String| ConfigError::build(Some("CRABCROP_DETECTORS_FILE"), reason);
    let mut boxes = Vec::new();
    let mut focal: Option<Arc<dyn crate::ai::FocalProvider>> = None;
    let mut active_focal: Option<String> = None;
    for decl in declarations {
        match decl.kind {
            DetectorKind::Boxes => {
                // Declared labels win over the model's own
                // vocabulary (issue #166), in both forms: a
                // labels path resolves to its class list
                // here, before the load, rather than taking
                // the fallback slot `CRABCROP_DETECT_LABELS`
                // uses for the built-in detector.
                let declared_classes = match &decl.labels {
                    Some(LabelsDecl::Inline(names)) => Some(names.clone()),
                    Some(LabelsDecl::Path(path)) => {
                        Some(crate::ai::read_labels(path).map_err(|e| {
                            failed(format!(
                                "cannot load declared detector {:?} (boxes) from {}: {e}",
                                decl.name, decl.model
                            ))
                        })?)
                    }
                    None => None,
                };
                // A labels file's vocabulary is held to the
                // same cap the parser puts on inline labels
                // (audit R2-27).
                let label_count = declared_classes.as_ref().map_or(0, Vec::len);
                if label_count > crate::config::MAX_DETECTOR_LABELS {
                    return Err(failed(format!(
                        "declared detector {:?}: the labels name {label_count} classes; the cap \
                         is {}",
                        decl.name,
                        crate::config::MAX_DETECTOR_LABELS
                    )));
                }
                let threshold = decl.threshold.unwrap_or(0.5);
                let provider = crate::ai::OnnxDetectionProvider::load_with_classes(
                    ort_dylib,
                    &decl.model,
                    declared_classes,
                    None,
                    threshold,
                )
                .map_err(|e| {
                    failed(format!(
                        "cannot load declared detector {:?} (boxes) from {}: {e}",
                        decl.name, decl.model
                    ))
                })?;
                boot_line!(
                    "declared detector {} (boxes) loaded from {} ({} classes, threshold {})",
                    decl.name,
                    decl.model,
                    crate::ai::DetectionProvider::describe(&provider).len(),
                    threshold
                );
                boxes.push(server::NamedDetector {
                    name: decl.name.clone(),
                    provider: Arc::new(provider),
                });
            }
            DetectorKind::Focal => {
                let provider =
                    crate::ai::OnnxFocalProvider::load(ort_dylib, &decl.model).map_err(|e| {
                        failed(format!(
                            "cannot load declared detector {:?} (focal) from {}: {e}",
                            decl.name, decl.model
                        ))
                    })?;
                if focal.is_none() {
                    boot_line!(
                        "declared detector {} (focal) loaded from {}",
                        decl.name,
                        decl.model
                    );
                    focal = Some(Arc::new(provider));
                    active_focal = Some(decl.name.clone());
                } else {
                    boot_line!(
                        "declared detector {} (focal) loaded from {} (standby: {} is the active focal provider)",
                        decl.name,
                        decl.model,
                        active_focal.as_deref().unwrap_or_default()
                    );
                }
            }
        }
    }
    Ok(DeclaredDetectors { boxes, focal })
}

/// The CLIP models' users, built over one load of the models
/// (issue #736): the tag provider with the threshold its meta
/// annotations compose with, the embedding provider built from
/// the same tagger (issue #172), and the moderation review
/// signals when moderation runs on CLIP prompts (issue #171).
struct ClipSetup {
    tagger: Arc<dyn crate::ai::TagProvider>,
    threshold: f32,
    embeddings: Arc<dyn crate::ai::EmbeddingProvider>,
    moderation: Option<Arc<dyn crate::ai::ModerationProvider>>,
}

/// One label set a load of the CLIP models gives back: the set
/// as a tag provider, and how many labels it holds.
type ClipLabelSet = (Arc<dyn crate::ai::TagProvider>, usize);

/// Build the CLIP users, when the CLIP set is configured:
/// preloaded like every other model, with a broken
/// configuration failing startup. With moderation on CLIP
/// prompts, the prompts load with the tags, over the same
/// image model (issue #736): one vision session and one
/// embedding memo, so a meta request that asks for tags and
/// moderation embeds its image once. The fallback used to load
/// the CLIP models a second time.
fn build_clip(
    ort_dylib: Option<&str>,
    config: Option<&ClipConfig>,
    moderation: Option<&ModerationConfig>,
) -> Result<Option<ClipSetup>, ConfigError> {
    build_clip_from(config, moderation, |config, label_sets| {
        let sets = crate::ai::OnnxClipProvider::load_sets(
            ort_dylib,
            &config.image_model,
            &config.text_model,
            &config.tokenizer,
            label_sets,
        )?;
        Ok(sets
            .into_iter()
            .map(|set| {
                let labels = set.label_count();
                (Arc::new(set) as Arc<dyn crate::ai::TagProvider>, labels)
            })
            .collect())
    })
}

/// [`build_clip`] with the load named: `load` loads the CLIP
/// models once for the label sets it is handed and gives back
/// one set for each, in order. Boot hands it the ONNX load; the
/// tests count its calls.
fn build_clip_from(
    config: Option<&ClipConfig>,
    moderation: Option<&ModerationConfig>,
    load: impl FnOnce(&ClipConfig, Vec<Vec<String>>) -> Result<Vec<ClipLabelSet>, crate::ai::AiError>,
) -> Result<Option<ClipSetup>, ConfigError> {
    let Some(config) = config else {
        return Ok(None);
    };
    let tagging = |e: crate::ai::AiError| {
        ConfigError::build(
            Some("CRABCROP_CLIP_IMAGE_MODEL"),
            format!("cannot load the CLIP tagging models: {e}"),
        )
    };
    let mut label_sets = vec![crate::ai::read_labels(&config.labels).map_err(tagging)?];
    let prompts = match moderation {
        Some(ModerationConfig::ClipPrompts { labels }) => Some(labels),
        _ => None,
    };
    if let Some(prompts) = prompts {
        label_sets.push(crate::ai::read_labels(prompts).map_err(|e| {
            ConfigError::build(
                Some("CRABCROP_MODERATION_LABELS"),
                format!("cannot load the CLIP moderation fallback: {e}"),
            )
        })?);
    }
    let mut sets = load(config, label_sets).map_err(tagging)?.into_iter();
    let mut next_set = || {
        sets.next().ok_or_else(|| {
            tagging(crate::ai::AiError::Load(
                "the load gave back fewer label sets than it was handed".to_string(),
            ))
        })
    };
    let (tagger, labels) = next_set()?;
    boot_line!(
        "CLIP tagging loaded ({labels} labels, threshold {})",
        config.threshold
    );
    // The embedding provider wraps the same
    // tagger (issue #172): the vector the tag
    // scores are computed from, surfaced with the
    // image model's identity.
    let embeddings = Arc::new(crate::ai::ClipEmbeddingProvider::new(
        tagger.clone(),
        config.image_model.clone(),
    ));
    let moderation = match prompts {
        Some(_) => {
            let (prompts, count) = next_set()?;
            boot_line!(
                "moderation review signals loaded from {} ({count} prompt labels)",
                config.image_model
            );
            let provider: Arc<dyn crate::ai::ModerationProvider> = Arc::new(
                crate::ai::ClipModerationProvider::new(prompts, config.image_model.clone()),
            );
            Some(provider)
        }
        None => None,
    };
    Ok(Some(ClipSetup {
        tagger,
        // The threshold is presentation, applied where the
        // meta annotation is composed (issue #152), so it
        // travels with the provider to the server state rather
        // than living inside the provider.
        threshold: config.threshold,
        embeddings,
        moderation,
    }))
}

/// Build the moderation verdict classifier (issue #171) from
/// `CRABCROP_MODERATION_MODEL`, preloaded like every other
/// provider, with a broken configuration failing startup. The
/// CLIP zero-shot fallback, for a labels file without a model,
/// is built with the tagger: [`build_clip`].
fn build_moderation(
    ort_dylib: Option<&str>,
    model: &str,
    labels: Option<&str>,
) -> Result<Arc<dyn crate::ai::ModerationProvider>, ConfigError> {
    // With a model, the labels file names its output
    // categories; the provider checks the count
    // against its probe at load.
    let labels = match labels {
        Some(path) => Some(crate::ai::read_labels(path).map_err(|e| {
            ConfigError::build(
                Some("CRABCROP_MODERATION_LABELS"),
                format!("cannot read the moderation labels: {e}"),
            )
        })?),
        None => None,
    };
    let provider =
        crate::ai::OnnxModerationProvider::load(ort_dylib, model, labels).map_err(|e| {
            ConfigError::build(
                Some("CRABCROP_MODERATION_MODEL"),
                format!("cannot load the moderation model: {e}"),
            )
        })?;
    boot_line!(
        "moderation verdicts loaded from {model} ({} categories)",
        provider.labels().len()
    );
    Ok(Arc::new(provider))
}

/// Build the aesthetic head, when configured (issue #172):
/// an operator-supplied LAION linear head, scored against
/// the CLIP tagger's embedding in meta (`Config::from_env`
/// refuses a head without the CLIP set). A malformed head
/// file fails its load here, at boot, like every other
/// configured artifact. A dimension mismatch between the
/// head and the encoder is NOT an error: meta reports it
/// per request, fail-soft (see `AestheticHead::score`).
fn build_aesthetic(
    path: Option<&str>,
) -> Result<Option<Arc<crate::ai::AestheticHead>>, ConfigError> {
    let Some(path) = path else {
        return Ok(None);
    };
    let head = crate::ai::AestheticHead::load(path).map_err(|e| {
        ConfigError::build(
            Some("CRABCROP_AESTHETIC_HEAD"),
            format!("cannot load the aesthetic head: {e}"),
        )
    })?;
    boot_line!(
        "aesthetic head loaded from {path} (expects a {}-dimensional embedding)",
        head.expected_dim()
    );
    Ok(Some(Arc::new(head)))
}

/// Build the OCR provider, when configured (issue #177): a
/// PP-OCR-family detection and recognition model pair plus
/// the recognition model's character dictionary, preloaded
/// and probed like every other provider.
fn build_ocr(
    ort_dylib: Option<&str>,
    config: Option<&OcrConfig>,
) -> Result<Option<Arc<dyn crate::ai::OcrProvider>>, ConfigError> {
    let Some(OcrConfig {
        detect,
        recognize,
        dict,
        language,
    }) = config
    else {
        return Ok(None);
    };
    let provider = crate::ai::OnnxOcrProvider::load(ort_dylib, detect, recognize, dict, language)
        .map_err(|e| {
        ConfigError::build(
            Some("CRABCROP_OCR_DETECT_MODEL"),
            format!("cannot load the OCR models: {e}"),
        )
    })?;
    boot_line!(
        "OCR loaded from {detect} (detection) and {recognize} (recognition), \
         dictionary {dict} ({} characters), language {language}",
        provider.dict_len()
    );
    Ok(Some(Arc::new(provider)))
}

// The library's test helpers are not visible to this
// crate: its scratch directories come in by path, as in
// the integration tests. Not every item is used here.
#[cfg(test)]
#[allow(dead_code)]
#[path = "test_support/scratch.rs"]
mod test_support;

// So does the writer of fake tools' scripts: the PDF
// renderer's boot check runs them (issue #715).
#[cfg(test)]
#[allow(dead_code)]
#[path = "test_support/script.rs"]
mod test_script;

// And so does the writer of head saves: the aesthetic
// head's boot error is checked on one (issue #760).
#[cfg(test)]
#[path = "test_support/head_archive.rs"]
mod test_head_archive;

#[cfg(test)]
#[path = "main/tests.rs"]
mod tests;
