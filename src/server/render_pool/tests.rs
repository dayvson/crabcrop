//! The render pool (issue #802): where its threads run, and at
//! what priority.

use super::{MAX_RENDER_NICE, RenderPool};

#[tokio::test]
async fn nice_zero_runs_renders_on_the_shared_blocking_threads() {
    let pool = RenderPool::new(0).unwrap();
    assert_eq!(pool.nice(), 0);
    assert!(pool.runtime.is_none());
    assert_eq!(pool.spawn(|| 2 + 2).await.unwrap(), 4);
    assert!(
        pool.describe()
            .starts_with("render priority: the server's own")
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn renders_run_on_threads_of_their_own_nicer_than_the_server() {
    use rustix::process::getpriority_process;
    // The pool's threads start from the priority of the thread
    // that starts them, this test's.
    let server = getpriority_process(None).unwrap();
    let pool = RenderPool::new(3).unwrap();
    assert_eq!(pool.nice(), 3);
    let (name, nice) = pool
        .spawn(|| {
            (
                std::thread::current().name().map(str::to_owned),
                getpriority_process(None).unwrap(),
            )
        })
        .await
        .unwrap();
    assert_eq!(name.as_deref(), Some("crabcrop-render"));
    assert_eq!(nice, (server + 3).min(MAX_RENDER_NICE));
    assert_eq!(
        pool.describe(),
        "render priority: 3 steps nicer than the server's own"
    );
    // Every other piece of blocking work keeps the server's
    // priority: the lowering never reaches a shared thread.
    let shared = tokio::task::spawn_blocking(|| getpriority_process(None).unwrap())
        .await
        .unwrap();
    assert_eq!(shared, server);
    // So does the thread that asked.
    assert_eq!(getpriority_process(None).unwrap(), server);
    // A panic in a render is the handle's error, as on the
    // shared threads.
    let panicked = pool.spawn(|| panic!("a render panicked")).await;
    assert!(panicked.unwrap_err().is_panic());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_step_past_the_lowest_priority_stops_there() {
    let pool = RenderPool::new(40).unwrap();
    assert_eq!(pool.nice(), MAX_RENDER_NICE);
    let nice = pool
        .spawn(|| rustix::process::getpriority_process(None).unwrap())
        .await
        .unwrap();
    assert_eq!(nice, MAX_RENDER_NICE);
}
