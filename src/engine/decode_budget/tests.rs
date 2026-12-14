//! The decode buffer budget on its own (issue #833): what an
//! account holds, when it waits, in what order, and what it
//! answers when the wait runs out.

use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use super::{DecodeBudget, ceiling, held, hold_decode, hold_watermarks};
use crate::engine::EngineError;
use crate::engine::limits::MAX_DECODE_ALLOC;

/// Long enough that a wait meant to be granted never runs out
/// on a loaded test host.
const LONG: Duration = Duration::from_secs(30);

/// Hold `bytes` of `budget` on a thread of its own until `release`
/// receives, and say on `held` once it holds them.
fn holder(budget: &DecodeBudget, bytes: u64) -> (mpsc::Sender<()>, thread::JoinHandle<()>) {
    let (release, wait) = mpsc::channel::<()>();
    let (held_tx, held_rx) = mpsc::channel::<()>();
    let budget = budget.clone();
    let handle = thread::spawn(move || {
        let _account = budget.open_waiting(None, LONG);
        hold_decode(bytes).unwrap();
        held_tx.send(()).unwrap();
        let _ = wait.recv();
    });
    held_rx.recv().unwrap();
    (release, handle)
}

/// Wait until `budget` has `waits` waits in line.
fn until_queued(budget: &DecodeBudget, waits: usize) {
    let start = Instant::now();
    while budget.waiting() < waits {
        assert!(start.elapsed() < LONG, "no wait joined the line");
        thread::sleep(Duration::from_millis(1));
    }
}

/// Whether `budget` had `waits` waits in line before the thread
/// of `leaver`, one of them, ended. For a wait that gives up by
/// itself: [`until_queued`] would go on looking for a line that
/// had formed and gone.
fn queued_before_it_left<T>(
    budget: &DecodeBudget,
    waits: usize,
    leaver: &thread::JoinHandle<T>,
) -> bool {
    loop {
        if budget.waiting() >= waits {
            return true;
        }
        if leaver.is_finished() {
            return false;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn an_account_holds_the_most_a_decode_asked_for_and_gives_it_all_back() {
    let budget = DecodeBudget::new(1000);
    {
        let _account = budget.open(None);
        hold_decode(400).unwrap();
        assert_eq!(budget.in_use(), 400);
        // A later decode follows one whose buffers are gone: the
        // most either asked for, not their sum.
        hold_decode(300).unwrap();
        assert_eq!(budget.in_use(), 400);
        hold_decode(500).unwrap();
        assert_eq!(budget.in_use(), 500);
        // Watermarks stay decoded beside the source: they add.
        hold_watermarks(200).unwrap();
        assert_eq!((budget.in_use(), held()), (700, 700));
    }
    assert_eq!(budget.in_use(), 0);
    assert_eq!(held(), 0);
}

#[test]
fn a_figure_past_the_capacity_holds_the_capacity() {
    let budget = DecodeBudget::new(1000);
    let _account = budget.open(None);
    hold_decode(5000).unwrap();
    assert_eq!(budget.in_use(), 1000);
}

#[test]
fn without_an_account_nothing_is_held_and_the_ceiling_is_the_fixed_limit() {
    assert_eq!(ceiling(), MAX_DECODE_ALLOC);
    hold_decode(u64::MAX).unwrap();
    hold_watermarks(u64::MAX).unwrap();
    assert_eq!(held(), 0);
}

#[test]
fn under_an_account_the_ceiling_is_the_capacity_and_never_below_the_fixed_limit() {
    let big = DecodeBudget::new(4 * MAX_DECODE_ALLOC);
    {
        let _account = big.open(None);
        assert_eq!(ceiling(), 4 * MAX_DECODE_ALLOC);
    }
    let small = DecodeBudget::new(MAX_DECODE_ALLOC / 2);
    {
        let _account = small.open(None);
        assert_eq!(ceiling(), MAX_DECODE_ALLOC);
    }
    assert_eq!(ceiling(), MAX_DECODE_ALLOC);
}

#[test]
fn a_decode_waits_for_bytes_given_back() {
    let budget = DecodeBudget::new(100);
    let (release, holding) = holder(&budget, 80);
    let waiter = {
        let budget = budget.clone();
        thread::spawn(move || {
            let _account = budget.open_waiting(None, LONG);
            let result = hold_decode(50);
            (result, budget.in_use())
        })
    };
    until_queued(&budget, 1);
    release.send(()).unwrap();
    holding.join().unwrap();
    let (result, in_use) = waiter.join().unwrap();
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(in_use, 50);
    assert_eq!(budget.in_use(), 0);
}

#[test]
fn a_full_budget_sheds_once_the_wait_runs_out() {
    let budget = DecodeBudget::new(100);
    let (release, holding) = holder(&budget, 100);
    let start = Instant::now();
    let result = {
        let _account = budget.open_waiting(None, Duration::from_millis(200));
        hold_decode(1)
    };
    let waited = start.elapsed();
    assert!(matches!(result, Err(EngineError::Busy)), "{result:?}");
    assert!(waited >= Duration::from_millis(200), "{waited:?}");
    // The shed wait left the line and holds nothing.
    assert_eq!(budget.waiting(), 0);
    assert_eq!(budget.in_use(), 100);
    release.send(()).unwrap();
    holding.join().unwrap();
    assert_eq!(budget.in_use(), 0);
}

#[test]
fn a_wait_the_deadline_cuts_short_is_the_deadlines_error() {
    let budget = DecodeBudget::new(100);
    let (release, holding) = holder(&budget, 100);
    let start = Instant::now();
    let result = {
        let _account = budget.open_waiting(Some(start + Duration::from_millis(150)), LONG);
        hold_decode(1)
    };
    let waited = start.elapsed();
    assert!(matches!(result, Err(EngineError::Timeout)), "{result:?}");
    assert!(waited < LONG / 2, "{waited:?}");
    release.send(()).unwrap();
    holding.join().unwrap();
}

#[test]
fn the_wait_is_one_allowance_for_the_whole_job() {
    let budget = DecodeBudget::new(100);
    let (release, holding) = holder(&budget, 100);
    let _account = budget.open_waiting(None, Duration::from_millis(400));
    let first = Instant::now();
    assert!(matches!(hold_decode(1), Err(EngineError::Busy)));
    assert!(first.elapsed() >= Duration::from_millis(400));
    // Nothing of the allowance is left for a second wait.
    let second = Instant::now();
    assert!(matches!(hold_watermarks(1), Err(EngineError::Busy)));
    assert!(
        second.elapsed() < Duration::from_millis(200),
        "{:?}",
        second.elapsed()
    );
    release.send(()).unwrap();
    holding.join().unwrap();
}

#[test]
fn bytes_go_to_the_waits_in_the_order_they_asked() {
    let budget = DecodeBudget::new(100);
    let (release, holding) = holder(&budget, 90);
    // A large decode asks first and waits for room.
    let large = {
        let budget = budget.clone();
        thread::spawn(move || {
            let _account = budget.open_waiting(None, LONG);
            let result = hold_decode(60);
            (result, Instant::now())
        })
    };
    until_queued(&budget, 1);
    // A small one asks after it. The 10 bytes left would fit it,
    // but it waits its turn behind the large one, and its own
    // short wait runs out there.
    let small = {
        let _account = budget.open_waiting(None, Duration::from_millis(200));
        hold_decode(5)
    };
    assert!(matches!(small, Err(EngineError::Busy)), "{small:?}");
    let released = Instant::now();
    release.send(()).unwrap();
    holding.join().unwrap();
    let (result, granted) = large.join().unwrap();
    assert!(result.is_ok(), "{result:?}");
    assert!(granted >= released);
    assert_eq!(budget.in_use(), 0);
}

#[test]
fn a_wait_that_leaves_the_line_lets_the_next_one_in() {
    let budget = DecodeBudget::new(100);
    let (release, holding) = holder(&budget, 90);
    // The test has to see the second wait in line behind the
    // first before the first gives up, and on a busy host the
    // first one's 200 ms ran out sooner (issue #895). A round
    // that did not see the two in line together shows nothing
    // either way, and is run again with twice the allowance.
    let mut allowance = Duration::from_millis(200);
    let (left_at, let_in_at) = loop {
        // First in line: a wait that can never fit while the
        // holder holds, and gives up.
        let impatient = {
            let budget = budget.clone();
            thread::spawn(move || {
                let _account = budget.open_waiting(None, allowance);
                (hold_decode(50), Instant::now())
            })
        };
        let first = queued_before_it_left(&budget, 1, &impatient);
        // Second in line: fits beside the holder once it is first.
        let patient = {
            let budget = budget.clone();
            thread::spawn(move || {
                let _account = budget.open_waiting(None, LONG);
                (hold_decode(10), Instant::now())
            })
        };
        let both = first && queued_before_it_left(&budget, 2, &impatient);
        let (gave_up, left_at) = impatient.join().unwrap();
        assert!(matches!(gave_up, Err(EngineError::Busy)), "{gave_up:?}");
        let (let_in, let_in_at) = patient.join().unwrap();
        assert!(let_in.is_ok(), "{let_in:?}");
        if both {
            break (left_at, let_in_at);
        }
        allowance *= 2;
        assert!(
            allowance < LONG / 2,
            "no wait joined the line behind the first"
        );
    };
    // The second was let in when the first left, not when its
    // own wait ran out, which would be more than half of `LONG`
    // later: the first one's allowance is less than that.
    let after = let_in_at.saturating_duration_since(left_at);
    assert!(after < LONG / 2, "{after:?}");
    release.send(()).unwrap();
    holding.join().unwrap();
    assert_eq!(budget.in_use(), 0);
}

#[test]
fn an_account_opened_inside_another_puts_the_outer_one_back() {
    let budget = DecodeBudget::new(1000);
    let _outer = budget.open(None);
    hold_decode(100).unwrap();
    {
        let _inner = budget.open(None);
        assert_eq!(held(), 0);
        hold_decode(50).unwrap();
        assert_eq!(budget.in_use(), 150);
    }
    assert_eq!(held(), 100);
    assert_eq!(budget.in_use(), 100);
}

#[test]
fn a_busy_engine_error_reads_as_overload() {
    assert_eq!(
        EngineError::Busy.to_string(),
        "the decode buffer budget stayed full"
    );
}
