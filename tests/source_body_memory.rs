//! What a charged source body holds in memory against what it
//! charges to the source buffer budget (issue #819), from
//! outside the crate and under a counting allocator. The
//! allocator keeps the live bytes of every allocation of
//! 512 KiB or more: each body buffer below ends at that size
//! or more, and the HTTP client's read buffer, which grows to
//! 408 KiB at most, is never counted. The count is global to
//! this test binary, so the binary holds one test.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::Duration;

use crabcrop::loader::{Loader, LoopEntries, MediaAdmission, SourceBudget};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// The global allocator of this test binary: the system
/// allocator, plus the live bytes of the allocations of at
/// least [`COUNTED`] bytes.
struct Counting;

/// The smallest allocation counted.
const COUNTED: usize = 512 * 1024;

/// The live bytes of the counted allocations.
static LIVE: AtomicIsize = AtomicIsize::new(0);

fn note(size: usize, sign: isize) {
    if size >= COUNTED {
        LIVE.fetch_add(sign * size as isize, Ordering::Relaxed);
    }
}

// SAFETY: every method forwards to `System` unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            note(layout.size(), 1);
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            note(layout.size(), 1);
        }
        ptr
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let moved = unsafe { System.realloc(ptr, layout, new_size) };
        if !moved.is_null() {
            note(layout.size(), -1);
            note(new_size, 1);
        }
        moved
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        note(layout.size(), -1);
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// An origin that answers `/<length>/<name>` with `length`
/// bytes, all sevens, in writes of 64 KiB, declaring the
/// length when `declared` is set and otherwise ending the body
/// by closing the connection. With `sent`, it sends only the
/// first `sent` bytes and then holds the connection for 30
/// seconds.
async fn spawn_origin(declared: bool, sent: Option<usize>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match socket.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let line = String::from_utf8_lossy(&request);
                let length: usize = line
                    .split(' ')
                    .nth(1)
                    .and_then(|path| path.split('/').nth(1))
                    .and_then(|n| n.parse().ok())
                    .unwrap();
                let declared = if declared {
                    format!("Content-Length: {length}\r\n")
                } else {
                    String::new()
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\n{declared}Connection: close\r\n\r\n"
                );
                if socket.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                let mut left = sent.unwrap_or(length);
                while left > 0 {
                    let n = left.min(64 * 1024);
                    if socket.write_all(&vec![7u8; n]).await.is_err() {
                        return;
                    }
                    left -= n;
                }
                if sent.is_some() {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
            });
        }
    });
    format!("http://{addr}")
}

/// A loader charging its loads against `budget`.
async fn loader(budget: &SourceBudget) -> Arc<Loader> {
    let loader = Loader::new(10 << 20, Duration::from_secs(20))
        .unwrap()
        .with_source_budget(budget.clone());
    tokio::time::sleep(Duration::from_millis(200)).await;
    Arc::new(loader)
}

/// Load `lengths` from `origin` at once, each charged against
/// `budget` as a request of its own, and once all have
/// arrived return the counted bytes their buffers hold, the
/// bytes the budget is charged, and each body's length and
/// buffer capacity. The bodies and their charges are dropped
/// before it returns.
async fn arrived(
    origin: &str,
    budget: &SourceBudget,
    lengths: &[usize],
) -> (isize, usize, Vec<(usize, usize)>) {
    let loader = loader(budget).await;
    let before = LIVE.load(Ordering::Relaxed);
    let loads: Vec<_> = lengths
        .iter()
        .enumerate()
        .map(|(i, length)| {
            let (loader, budget) = (loader.clone(), budget.clone());
            let url = format!("{origin}/{length}/b{i}.png");
            tokio::spawn(async move {
                let charge = budget.charge(Duration::from_secs(5));
                let body = loader
                    .load_media_charged(
                        &url,
                        MediaAdmission::default(),
                        &charge,
                        &LoopEntries::default(),
                    )
                    .await
                    .unwrap();
                (body, charge)
            })
        })
        .collect();
    let mut kept = Vec::new();
    for load in loads {
        kept.push(load.await.unwrap());
    }
    let live = LIVE.load(Ordering::Relaxed) - before;
    let charged = budget.in_use();
    let shapes = kept
        .iter()
        .map(|(body, _)| (body.len(), body.capacity()))
        .collect();
    drop(kept);
    assert_eq!(budget.in_use(), 0, "dropped bodies gave their charge back");
    (live, charged, shapes)
}

/// Load `lengths` from `origin`, an origin that stops sending,
/// at once, each charged against `budget`, and once they have
/// fallen behind (two windows of arrival have closed) return
/// the counted bytes their buffers hold and the bytes the
/// budget is charged. The loads are cancelled before it
/// returns, and give their charge back.
async fn stopped(origin: &str, budget: &SourceBudget, lengths: &[usize]) -> (isize, usize) {
    let loader = loader(budget).await;
    let before = LIVE.load(Ordering::Relaxed);
    let loads: Vec<_> = lengths
        .iter()
        .enumerate()
        .map(|(i, length)| {
            let (loader, budget) = (loader.clone(), budget.clone());
            let url = format!("{origin}/{length}/s{i}.png");
            tokio::spawn(async move {
                let charge = budget.charge(Duration::from_secs(5));
                let _ = loader
                    .load_media_charged(
                        &url,
                        MediaAdmission::default(),
                        &charge,
                        &LoopEntries::default(),
                    )
                    .await;
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(3500)).await;
    let live = LIVE.load(Ordering::Relaxed) - before;
    let charged = budget.in_use();
    for load in &loads {
        load.abort();
    }
    for load in loads {
        let _ = load.await;
    }
    assert_eq!(budget.in_use(), 0, "cancelled loads gave their charge back");
    (live, charged)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn charged_bodies_hold_about_what_they_are_charged() {
    let budget = SourceBudget::new(64 << 20);
    // Three bodies of each size the issue measured: one under
    // the 1 MiB read-ahead, two past it.
    let lengths: Vec<usize> = [600_000, 1_500_000, 3_000_000]
        .into_iter()
        .flat_map(|length| [length; 3])
        .collect();

    // A body that declares its length reserves what its
    // charge grants, its read-ahead and then its whole
    // length, and ends with a buffer of exactly its length,
    // where `Vec` doubling left up to twice it.
    let declared = spawn_origin(true, None).await;
    let (live, charged, shapes) = arrived(&declared, &budget, &lengths).await;
    assert_eq!(charged, lengths.iter().sum::<usize>());
    for (length, capacity) in shapes {
        assert_eq!(capacity, length, "a body that declares {length} bytes");
    }
    assert!(
        live.abs_diff(charged as isize) <= charged / 20,
        "bodies that declare their length hold {live} bytes of buffer, charged {charged}"
    );

    // A body that declares no length grows its buffer as it
    // arrives, to less than twice its bytes.
    let undeclared = spawn_origin(false, None).await;
    let (live, charged, shapes) = arrived(&undeclared, &budget, &lengths).await;
    assert_eq!(charged, lengths.iter().sum::<usize>());
    for (length, capacity) in shapes {
        assert!(
            capacity >= length && capacity < 2 * length,
            "a body of {length} undeclared bytes has a buffer of {capacity}"
        );
    }
    assert!(
        live > 0 && live <= 2 * charged as isize,
        "bodies that declare no length hold {live} bytes of buffer, charged {charged}"
    );

    // Bodies that declare 1,000,000 or 4,000,000 bytes, send
    // 600,000 or 1,500,000 and stop. Each reserved its grant
    // (the whole 1,000,000, or past the read-ahead the whole
    // 4,000,000) while it kept up; once it has fallen behind
    // and is charged only what it received, its buffer gives
    // back the room it reserved past those bytes.
    let short = spawn_origin(true, Some(600_000)).await;
    let (live, charged) = stopped(&short, &budget, &[1_000_000; 4]).await;
    assert_eq!(charged, 4 * 600_000, "each is charged what it received");
    assert!(
        live.abs_diff(charged as isize) <= charged / 20,
        "stopped bodies hold {live} bytes of buffer, charged {charged}"
    );
    let long = spawn_origin(true, Some(1_500_000)).await;
    let (live, charged) = stopped(&long, &budget, &[4_000_000; 4]).await;
    assert_eq!(charged, 4 * 1_500_000, "each is charged what it received");
    assert!(
        live.abs_diff(charged as isize) <= charged / 20,
        "stopped bodies hold {live} bytes of buffer, charged {charged}"
    );
}
