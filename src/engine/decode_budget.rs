//! The decode buffer budget (issue #833): one account, for the
//! whole process, of the decoded-image bytes renders and upload
//! validations hold, against a capacity the operator sets
//! (`CRABCROP_DECODE_BUFFER_MAX_MB`).
//!
//! A render opens an account on the thread its job runs on
//! ([`DecodeBudget::open`]) and closes it when the job ends. While
//! it is open, each decode holds its working set in it before the
//! decoder opens the file: the frame it decodes and the buffers
//! held right beside the frame (see [`hold_decode`]). A decode
//! that finds too little room waits, behind the decodes that
//! asked first, for at most [`DECODE_BUDGET_WAIT`] in all, and
//! never past the job's processing deadline; then it fails with
//! [`EngineError::Busy`], which the server answers with
//! `503 server_busy` and `Retry-After`. Closing the account gives
//! every byte back.
//!
//! The per-format working-set limits of issues #718 and #820
//! (a progressive JPEG's coefficients, an animation's frames)
//! are held to [`ceiling`]: the budget's capacity under an open
//! account, so a large file waits for headroom instead of being
//! refused against a fixed figure, and [`MAX_DECODE_ALLOC`]
//! where no account is open (the crate used as a library, and
//! the fuzz harness), as before. The limit on one decoded frame, its
//! sides and its bytes, does not move.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::EngineError;
use super::limits::MAX_DECODE_ALLOC;

/// How long one render, or one upload validation, may wait in
/// all for decode buffer budget before it sheds with a 503: the
/// stills gate's wait, as the source buffer budget's is.
pub const DECODE_BUDGET_WAIT: Duration = Duration::from_secs(5);

/// The budget's default share per processing lane permit, in
/// bytes: room for the largest frame the decode limits admit,
/// [`MAX_DECODE_ALLOC`], with one frame-sized buffer beside it.
pub const DECODE_BUDGET_PER_PERMIT: u64 = 2 * MAX_DECODE_ALLOC;

/// The process-wide decode buffer budget. Clones share one
/// budget. Bytes are granted in the order they were asked for,
/// so a large decode waiting for room is not passed over, for
/// the length of its wait, by smaller ones arriving after it.
#[derive(Debug, Clone)]
pub struct DecodeBudget {
    pool: Arc<Pool>,
}

#[derive(Debug)]
struct Pool {
    capacity: u64,
    /// The wait each account opened on the budget has in all.
    wait: Duration,
    state: Mutex<PoolState>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct PoolState {
    in_use: u64,
    /// The tickets of the waits in progress, oldest first.
    queue: VecDeque<u64>,
    next_ticket: u64,
}

impl DecodeBudget {
    /// A budget of `capacity` bytes.
    pub fn new(capacity: u64) -> Self {
        Self::with_wait(capacity, DECODE_BUDGET_WAIT)
    }

    /// A budget of `capacity` bytes whose accounts wait `wait`
    /// in all, so a test can see a shed without waiting
    /// [`DECODE_BUDGET_WAIT`].
    pub(crate) fn with_wait(capacity: u64, wait: Duration) -> Self {
        Self {
            pool: Arc::new(Pool {
                capacity,
                wait,
                state: Mutex::new(PoolState::default()),
                changed: Condvar::new(),
            }),
        }
    }

    /// The budget, in bytes.
    pub fn capacity(&self) -> u64 {
        self.pool.capacity
    }

    /// Bytes held against the budget right now.
    pub fn in_use(&self) -> u64 {
        self.lock().in_use
    }

    /// How many decodes are waiting for room right now.
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        self.lock().queue.len()
    }

    fn lock(&self) -> MutexGuard<'_, PoolState> {
        self.pool
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Open an account against the budget on this thread, for
    /// one render (`deadline` its processing deadline) or one
    /// upload validation (`None`). Decodes on this thread hold
    /// their bytes in it until the returned scope drops, which
    /// gives them all back.
    pub fn open(&self, deadline: Option<Instant>) -> AccountScope {
        self.open_waiting(deadline, self.pool.wait)
    }

    /// [`DecodeBudget::open`] with a wait of `wait` in all.
    pub(crate) fn open_waiting(&self, deadline: Option<Instant>, wait: Duration) -> AccountScope {
        let account = Account {
            budget: self.clone(),
            deadline,
            wait_left: wait,
            decode: 0,
            watermarks: 0,
        };
        let outer = OPEN.with(|open| open.borrow_mut().replace(account));
        AccountScope {
            outer,
            _this_thread: PhantomData,
        }
    }

    /// Take `bytes` (at most the capacity), in turn behind the
    /// waits already in progress, waiting until `until` at the
    /// latest. False when the wait ran out, with nothing taken.
    fn take(&self, bytes: u64, until: Instant) -> bool {
        let capacity = self.pool.capacity;
        let mut state = self.lock();
        if state.queue.is_empty() && state.in_use + bytes <= capacity {
            state.in_use += bytes;
            return true;
        }
        let ticket = state.next_ticket;
        state.next_ticket += 1;
        state.queue.push_back(ticket);
        loop {
            if state.queue.front() == Some(&ticket) && state.in_use + bytes <= capacity {
                state.queue.pop_front();
                state.in_use += bytes;
                // The wait behind this one may fit in what is left.
                self.pool.changed.notify_all();
                return true;
            }
            let now = Instant::now();
            if now >= until {
                state.queue.retain(|t| *t != ticket);
                // A wait behind this one may be first in line now.
                self.pool.changed.notify_all();
                return false;
            }
            state = self
                .pool
                .changed
                .wait_timeout(state, until - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn give_back(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let mut state = self.lock();
        state.in_use = state.in_use.saturating_sub(bytes);
        drop(state);
        self.pool.changed.notify_all();
    }
}

/// One job's holdings: what its decodes hold and what its
/// watermark and overlay images hold, the wait it has left, and
/// its deadline.
struct Account {
    budget: DecodeBudget,
    deadline: Option<Instant>,
    wait_left: Duration,
    /// The most any decode of the job has held (see
    /// [`hold_decode`]).
    decode: u64,
    /// The watermark and overlay images the job holds together
    /// (see [`hold_watermarks`]).
    watermarks: u64,
}

thread_local! {
    /// The account the job running on this thread opened.
    static OPEN: RefCell<Option<Account>> = const { RefCell::new(None) };
}

/// An open account (see [`DecodeBudget::open`]). Dropping it
/// closes the account and gives back every byte it holds. It
/// belongs to the thread that opened it.
#[must_use = "the account closes when the scope drops"]
pub struct AccountScope {
    /// An account this one replaced on the thread, put back when
    /// this one closes. None in practice: a job opens one.
    outer: Option<Account>,
    _this_thread: PhantomData<*const ()>,
}

impl Drop for AccountScope {
    fn drop(&mut self) {
        let closed =
            OPEN.with(|open| std::mem::replace(&mut *open.borrow_mut(), self.outer.take()));
        if let Some(account) = closed {
            account
                .budget
                .give_back(account.decode.saturating_add(account.watermarks));
        }
    }
}

/// The most one decode on this thread may hold: the budget's
/// capacity while an account is open, [`MAX_DECODE_ALLOC`]
/// otherwise. The working-set limits of issues #718 and #820
/// are held to it; the limit on one decoded frame is not.
pub(crate) fn ceiling() -> u64 {
    OPEN.with(|open| {
        open.borrow().as_ref().map_or(MAX_DECODE_ALLOC, |account| {
            account.budget.capacity().max(MAX_DECODE_ALLOC)
        })
    })
}

/// Hold `bytes` for the decode about to run on this thread: its
/// whole working set, the frame and what is held beside it, not
/// an increment. What the job's decodes hold is the most any of
/// them has asked for, never their sum: a decode the job runs
/// again (a hinted DPR factor stepped down, issue #529), and the
/// re-decodes of the quality search, follow one whose buffers
/// are gone. A figure past the capacity holds the capacity: the
/// working-set limits refuse a larger one first (see
/// [`ceiling`]), so only the allowance for what a decode holds
/// beside its frame is cut short, on a budget set below it.
///
/// Without an open account, nothing is held.
pub(crate) fn hold_decode(bytes: u64) -> Result<(), EngineError> {
    grow(|account| &mut account.decode, bytes)
}

/// Hold `bytes` for the watermark and overlay images of the job
/// on this thread, all of them together: they stay decoded for
/// the whole render, beside its source.
pub(crate) fn hold_watermarks(bytes: u64) -> Result<(), EngineError> {
    grow(|account| &mut account.watermarks, bytes)
}

fn grow(slot: impl Fn(&mut Account) -> &mut u64, bytes: u64) -> Result<(), EngineError> {
    OPEN.with(|open| {
        let mut open = open.borrow_mut();
        let Some(account) = open.as_mut() else {
            return Ok(());
        };
        let want = bytes.min(account.budget.capacity());
        let held = *slot(account);
        if want <= held {
            return Ok(());
        }
        let start = Instant::now();
        let mut until = start + account.wait_left;
        if let Some(deadline) = account.deadline {
            until = until.min(deadline);
        }
        let taken = account.budget.take(want - held, until);
        account.wait_left = account.wait_left.saturating_sub(start.elapsed());
        if taken {
            *slot(account) = want;
            return Ok(());
        }
        // A wait the deadline cut short is the deadline's error,
        // as every other check of it in a run is.
        if account
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(EngineError::Timeout);
        }
        Err(EngineError::Busy)
    })
}

/// What the job on this thread holds, decodes and watermarks
/// together; 0 without an open account.
#[cfg(test)]
pub(crate) fn held() -> u64 {
    OPEN.with(|open| {
        open.borrow()
            .as_ref()
            .map_or(0, |account| account.decode + account.watermarks)
    })
}

#[cfg(test)]
mod tests;
