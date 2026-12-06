//! Where renders run (issue #802): blocking threads of their own,
//! at a lower CPU priority than the runtime workers that answer
//! cache hits.
//!
//! A render is CPU work that runs for milliseconds to seconds; a
//! cache hit is a few hundred microseconds of the runtime's
//! workers. At one priority, a host busy with renders queues its
//! hits behind them in the scheduler. Renders run instead on
//! threads `CRABCROP_RENDER_NICE` steps nicer than the server's
//! own (10 by default), so the scheduler hands a hit's worker the
//! core first and the renders take the rest. On 4 cores, with 8
//! connections of hits beside 6 of renders, hit p99 fell from
//! 4.2 ms to 1.6 ms, and the renders, yielding the cores the hits
//! wanted, completed 24 a second instead of 41. A host with no
//! hits to answer gives the renders every core, as before (70
//! renders a second against 72, within the run-to-run spread),
//! since a nice value only weighs threads that want the same
//! core.
//!
//! The threads are a pool of their own because an unprivileged
//! thread cannot raise its priority back: a render on one of the
//! runtime's shared blocking threads would leave that thread
//! lowered for the disk tier and lookup work it runs next. The
//! tools and workers a render starts, and threads it starts,
//! inherit the lowered priority, as render work.
//!
//! Only Linux sets one thread's priority apart from the
//! process's: elsewhere, and with `CRABCROP_RENDER_NICE=0`,
//! renders run on the runtime's shared blocking threads at the
//! server's own priority.

use tokio::runtime::{Builder, Handle};
use tokio::task::JoinHandle;

/// How many steps nicer than the server renders run by
/// default: the value the issue measured.
pub const DEFAULT_RENDER_NICE: i32 = 10;

/// The largest step `CRABCROP_RENDER_NICE` takes: from the
/// default nice value 0, the lowest priority there is, 19.
pub const MAX_RENDER_NICE: i32 = 19;

/// Where renders run: see the module documentation. Clones share
/// one pool.
#[derive(Debug, Clone)]
pub struct RenderPool {
    /// The runtime whose blocking threads run renders, each
    /// lowered as it starts; `None` for the runtime's shared
    /// blocking threads.
    runtime: Option<Handle>,
    /// The steps nicer than the server the threads run at: 0
    /// on the shared threads.
    nice: i32,
}

impl RenderPool {
    /// Renders on the runtime's shared blocking threads, at the
    /// server's own priority, as every other piece of blocking
    /// work runs.
    pub fn shared() -> Self {
        Self {
            runtime: None,
            nice: 0,
        }
    }

    /// Renders on blocking threads of their own, `nice` steps
    /// nicer than the server (capped at the lowest priority,
    /// 19). With `nice` 0, or off Linux, this is
    /// [`RenderPool::shared`].
    ///
    /// The pool's runtime lives as long as the process: it runs
    /// nothing but the blocking threads, and a render still on
    /// one when the server stops is left behind, as the drain
    /// leaves any render past its grace.
    pub fn new(nice: i32) -> std::io::Result<Self> {
        if nice <= 0 || !cfg!(target_os = "linux") {
            return Ok(Self::shared());
        }
        let nice = nice.min(MAX_RENDER_NICE);
        // A current-thread runtime that no thread drives: it has
        // no workers, only the blocking threads `spawn` starts.
        let runtime = Builder::new_current_thread()
            .thread_name("crabcrop-render")
            .on_thread_start(move || lower_this_thread(nice))
            .build()?;
        let runtime: &'static tokio::runtime::Runtime = Box::leak(Box::new(runtime));
        Ok(Self {
            runtime: Some(runtime.handle().clone()),
            nice,
        })
    }

    /// The steps nicer than the server renders run at: 0 on the
    /// shared threads.
    pub fn nice(&self) -> i32 {
        self.nice
    }

    /// The boot line's account of where renders run.
    pub fn describe(&self) -> String {
        if self.nice > 0 {
            format!(
                "render priority: {} steps nicer than the server's own",
                self.nice
            )
        } else if cfg!(target_os = "linux") {
            "render priority: the server's own (CRABCROP_RENDER_NICE=0)".to_owned()
        } else {
            "render priority: the server's own (one thread's priority is set apart only on Linux)"
                .to_owned()
        }
    }

    /// Run `work` on one of the pool's threads, as
    /// [`tokio::task::spawn_blocking`] runs it on the shared
    /// ones: a panic in it is the handle's error.
    pub fn spawn<F, R>(&self, work: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        match &self.runtime {
            Some(runtime) => runtime.spawn_blocking(work),
            None => tokio::task::spawn_blocking(work),
        }
    }
}

/// Make the calling thread `nice` steps nicer than it started.
/// On Linux a nice value belongs to one thread, and
/// `setpriority(PRIO_PROCESS, 0)` sets the calling thread's
/// alone. Lowering a priority needs no privilege; a failure
/// leaves the thread at the server's own priority, said once.
fn lower_this_thread(nice: i32) {
    #[cfg(target_os = "linux")]
    {
        let lowered = rustix::process::getpriority_process(None).and_then(|now| {
            rustix::process::setpriority_process(None, (now + nice).min(MAX_RENDER_NICE))
        });
        if let Err(e) = lowered {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| {
                crate::stderr_line!(
                    "warning: cannot lower a render thread's priority ({e}); \
                     renders run at the server's own"
                );
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = nice;
}

#[cfg(test)]
mod tests;
