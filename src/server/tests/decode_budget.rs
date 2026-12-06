//! The decode buffer budget in the server (issue #833): a render,
//! or an upload's validation, holds its decode's working set in
//! the budget every request shares; one that finds too little
//! room waits for it behind the decodes holding it, and sheds with
//! `503 server_busy` and `Retry-After: 1` when its wait runs out.
//! `crabcrop_decode_buffer_bytes` counts what is held.

use super::*;
use crate::engine::DecodeBudget;
use std::sync::mpsc;
use std::time::Duration;

/// The budget.
const CAPACITY: u64 = 1_000_000;

/// What another decode holds: all but 40,000 bytes, too little
/// for a decode of [`test_png`], 100x60, which holds 48,000 bytes
/// with the buffer beside its frame.
const HELD: u64 = CAPACITY - 40_000;

/// The `crabcrop_decode_buffer_bytes` gauge.
async fn held_bytes(base: &str) -> u64 {
    metrics_text(base)
        .await
        .lines()
        .find_map(|line| line.strip_prefix("crabcrop_decode_buffer_bytes "))
        .and_then(|value| value.parse().ok())
        .expect("the gauge is exported")
}

/// Hold `bytes` of `budget` on a thread of its own, as another
/// render's decode does, until the returned sender sends or
/// drops.
fn hold(budget: &DecodeBudget, bytes: u64) -> (mpsc::Sender<()>, std::thread::JoinHandle<()>) {
    let (release, wait) = mpsc::channel::<()>();
    let (held_tx, held_rx) = mpsc::channel::<()>();
    let budget = budget.clone();
    let handle = std::thread::spawn(move || {
        let _account = budget.open(None);
        crate::engine::hold_decode(bytes).unwrap();
        held_tx.send(()).unwrap();
        let _ = wait.recv();
    });
    held_rx.recv().unwrap();
    (release, handle)
}

/// Give back what [`hold`] holds.
async fn release(held: (mpsc::Sender<()>, std::thread::JoinHandle<()>)) {
    let (release, handle) = held;
    release.send(()).unwrap();
    tokio::task::spawn_blocking(move || handle.join().unwrap())
        .await
        .unwrap();
}

/// A served app on `budget`, with the test metrics token.
async fn spawn_on(budget: &DecodeBudget) -> String {
    spawn_state(AppState {
        decode_budget: budget.clone(),
        ..base_test_state(false, Some(TEST_METRICS_TOKEN.to_string()))
    })
    .await
}

/// `GET` the signed `remainder` from `base` as JSON.
async fn get_signed_json_answer(base: &str, remainder: &str) -> reqwest::Response {
    client()
        .get(format!("{base}/{}/{remainder}", sign(remainder)))
        .header("Accept", "application/json")
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_render_sheds_with_503_once_its_wait_for_decode_buffer_runs_out() {
    let budget = DecodeBudget::with_wait(CAPACITY, Duration::from_millis(300));
    let base = spawn_on(&budget).await;
    let src = spawn_bytes_server(test_png()).await;
    let remainder = format!("50x30/{src}");
    let held = hold(&budget, HELD);
    assert_eq!(held_bytes(&base).await, HELD);
    let resp = get_signed_json_answer(&base, &remainder).await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(resp.headers().get(header::RETRY_AFTER).unwrap(), "1");
    let body: serde_json::Value = serde_json::from_str(&resp.text().await.unwrap()).unwrap();
    assert_eq!(body["error"]["code"], "server_busy");
    assert_eq!(
        body["error"]["message"],
        "server busy: too many decoded images held in memory"
    );
    // The shed render holds nothing.
    assert_eq!(held_bytes(&base).await, HELD);
    release(held).await;
    // The shed was not remembered as the URL's answer: with the
    // room back, the same request renders, and its job gives back
    // what it held when it ends.
    let resp = get_signed(&base, &remainder).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let img = image::load_from_memory(&resp.bytes().await.unwrap()).unwrap();
    assert_eq!((img.width(), img.height()), (50, 30));
    assert_eq!(held_bytes(&base).await, 0);
}

#[tokio::test]
async fn a_render_waits_for_decode_buffer_and_renders_once_it_is_given_back() {
    let budget = DecodeBudget::with_wait(CAPACITY, Duration::from_secs(30));
    let base = spawn_on(&budget).await;
    let src = spawn_bytes_server(test_png()).await;
    let remainder = format!("50x30/{src}");
    let held = hold(&budget, HELD);
    let request = {
        let (base, remainder) = (base.clone(), remainder.clone());
        tokio::spawn(async move { get_signed_json_answer(&base, &remainder).await })
    };
    // The render's decode joins the line and waits there.
    let start = Instant::now();
    while budget.waiting() == 0 {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "the render never waited for room"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(!request.is_finished());
    release(held).await;
    let resp = request.await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(budget.in_use(), 0);
}

#[tokio::test]
async fn an_upload_sheds_with_503_once_its_wait_for_decode_buffer_runs_out() {
    let dir = upload_dir("decode-budget");
    std::fs::create_dir_all(&dir).unwrap();
    let root = std::fs::canonicalize(&dir).unwrap();
    let budget = DecodeBudget::with_wait(CAPACITY, Duration::from_millis(300));
    let base = spawn_state(AppState {
        loader: Loader::with_defaults()
            .unwrap()
            .with_sources(crate::loader::SourceConfig {
                file_root: Some(root.clone()),
                ..Default::default()
            }),
        upload: Some(Arc::new(crate::upload::UploadStore::local(
            root,
            10 * 1024 * 1024,
            false,
        ))),
        decode_budget: budget.clone(),
        ..test_state()
    })
    .await;
    let name = "cat.png";
    let sig = crate::url::upload_signature(SECRET, name);
    let put = || {
        client()
            .put(format!("{base}/upload/{sig}/{name}"))
            .header("Accept", "application/json")
            .body(test_png())
            .send()
    };
    let held = hold(&budget, HELD);
    let resp = put().await.unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(resp.headers().get(header::RETRY_AFTER).unwrap(), "1");
    let body: serde_json::Value = serde_json::from_str(&resp.text().await.unwrap()).unwrap();
    assert_eq!(body["error"]["code"], "server_busy");
    // Nothing was stored, and the name is free for the retry.
    assert!(!dir.join(name).exists());
    release(held).await;
    let resp = put().await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    assert_eq!(budget.in_use(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}
