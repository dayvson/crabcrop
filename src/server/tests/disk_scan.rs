//! The disk tier's boot scan on a thread of its own (issue
//! #708): the server answers while the scan is stuck, and what
//! the scan finds afterwards is judged by what was done
//! meanwhile.

use super::disk_hang::{STUCK_DISK_LIMIT, disk_only_state, get_within};
use super::*;
use crate::storage::{OpKind, ScanPhase};

/// Holds every read the boot scan of `store` makes, on its own
/// thread only, until dropped, and reports each read it holds.
/// A hold also ends on its own after a backstop, so a failed
/// test cannot keep the scan thread waiting.
struct ScanReadsHeld {
    released: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl ScanReadsHeld {
    fn hold(
        store: &Arc<crate::storage::DiskStore>,
    ) -> (
        Self,
        tokio::sync::mpsc::UnboundedReceiver<std::path::PathBuf>,
    ) {
        let released = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let (held_tx, held) = tokio::sync::mpsc::unbounded_channel();
        let gate = released.clone();
        store.set_hold(Some(Arc::new(move |kind, path| {
            if kind == OpKind::Read
                && std::thread::current().name() == Some(crate::storage::SCAN_THREAD)
            {
                let _ = held_tx.send(path.to_path_buf());
                let (flag, wake) = &*gate;
                let done = flag.lock().unwrap();
                let _ = wake
                    .wait_timeout_while(done, std::time::Duration::from_secs(30), |done| !*done)
                    .unwrap();
            }
            Ok(())
        })));
        (ScanReadsHeld { released }, held)
    }
}

impl Drop for ScanReadsHeld {
    fn drop(&mut self) {
        let (flag, wake) = &*self.released;
        *flag.lock().unwrap() = true;
        wake.notify_all();
    }
}

#[tokio::test]
async fn the_server_answers_while_the_boot_scan_is_stuck_and_a_purge_sent_meanwhile_holds() {
    // Issue #708: the boot scan ran before the server listened,
    // so a disk that hung at boot left every request, /health
    // included, unanswered. With the scan stuck on a thread of
    // its own, the server answers: /health, a lookup of an
    // entry the scan has not indexed, which renders, and a
    // purge. Once the scan goes on, the entry the purge covers
    // does not come back.
    let dir = crate::test_support::scratch_dir("srv-scan-stuck");
    let (src, hits) = spawn_counting_server(200, "image/png", test_png()).await;
    let purged = format!("30x20/{src}");
    let rendered = format!("40x20/{src}");
    // A previous run renders both into its disk tier.
    {
        let state = Arc::new(disk_only_state(&dir, 16 * 1024 * 1024));
        let base = serve_state(&state).await;
        for remainder in [&purged, &rendered] {
            let resp = get_within(&base, remainder, "a seeding render").await;
            assert_eq!(resp.status(), StatusCode::OK);
        }
        assert_eq!(state.store.as_ref().unwrap().stats().0, 2);
    }
    let seeded = hits.load(Ordering::SeqCst);
    let store = Arc::new(crate::storage::DiskStore::unscanned(
        &dir,
        16 * 1024 * 1024,
        crate::url::entry_key(b"disk-key-test"),
    ));
    let (held, mut reads) = ScanReadsHeld::hold(&store);
    store.begin_scan();
    within(STUCK_DISK_LIMIT, "the scan's first read", reads.recv())
        .await
        .unwrap();
    let state = Arc::new(AppState {
        store: Some(store.clone()),
        presets: preset_test_map(),
        metrics_token: Some(TEST_METRICS_TOKEN.to_string().into()),
        ..test_state()
    });
    let base = serve_state(&state).await;
    let health = within(
        STUCK_DISK_LIMIT,
        "/health while the scan is stuck",
        client().get(format!("{base}/health")).send(),
    )
    .await
    .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    let resp = get_within(&base, &rendered, "a lookup while the scan is stuck").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(header(&resp, "cache-status"), "crabcrop; fwd=uri-miss");
    assert_eq!(hits.load(Ordering::SeqCst), seeded + 1);
    let sig = crate::url::purge_signature(SECRET, &purged);
    let resp = within(
        STUCK_DISK_LIMIT,
        "a purge while the scan is stuck",
        client().post(format!("{base}/purge/{sig}/{purged}")).send(),
    )
    .await
    .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    drop(held);
    let scanned = store.clone();
    let report = tokio::task::spawn_blocking(move || {
        scanned.wait_scan(
            std::time::Instant::now() + STUCK_DISK_LIMIT,
            ScanPhase::ended,
        )
    })
    .await
    .unwrap();
    assert_eq!(report.phase, ScanPhase::Done);
    // The copy rendered meanwhile is indexed, the purged one is
    // not, and its file goes.
    let keys = store.keys();
    assert_eq!(keys.len(), 1, "{keys:?}");
    assert!(keys[0].starts_with("40x20/"), "{keys:?}");
    let left = store
        .settle(tokio::time::Instant::now() + STUCK_DISK_LIMIT)
        .await;
    assert_eq!(left, crate::storage::Backlog::default());
    let files = std::fs::read_dir(&dir)
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".bin")
        })
        .count();
    assert_eq!(files, 1);
    let resp = get_within(&base, &rendered, "a hit after the scan").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = get_within(&base, &purged, "the purged key after the scan").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(header(&resp, "cache-status"), "crabcrop; fwd=uri-miss");
    assert_eq!(hits.load(Ordering::SeqCst), seeded + 2);
}

#[tokio::test]
async fn a_tombstone_read_while_the_boot_scan_runs_keeps_the_copy_it_covers_from_serving() {
    // Issue #708: a purge sent to another replica reaches this
    // one as a bucket tombstone, which can be read while the
    // scan runs. The scan indexes the copy the tombstone covers
    // like any other, and its first lookup is a miss that
    // deletes it, as for a copy indexed before the tombstone
    // came: the purged copy never serves.
    let dir = crate::test_support::scratch_dir("srv-scan-tombstone");
    let (src, hits) = spawn_counting_server(200, "image/png", test_png()).await;
    let remainder = format!("30x20/{src}");
    let key = {
        let state = Arc::new(disk_only_state(&dir, 16 * 1024 * 1024));
        let base = serve_state(&state).await;
        let resp = get_within(&base, &remainder, "a seeding render").await;
        assert_eq!(resp.status(), StatusCode::OK);
        state.store.as_ref().unwrap().keys().pop().unwrap()
    };
    let seeded = hits.load(Ordering::SeqCst);
    let store = Arc::new(crate::storage::DiskStore::unscanned(
        &dir,
        16 * 1024 * 1024,
        crate::url::entry_key(b"disk-key-test"),
    ));
    let (held, mut reads) = ScanReadsHeld::hold(&store);
    store.begin_scan();
    within(STUCK_DISK_LIMIT, "the scan's first read", reads.recv())
        .await
        .unwrap();
    let state = Arc::new(AppState {
        store: Some(store.clone()),
        presets: preset_test_map(),
        metrics_token: Some(TEST_METRICS_TOKEN.to_string().into()),
        ..test_state()
    });
    let base = serve_state(&state).await;
    // Another replica's purge of the key, still running.
    let base_key = key.split('#').next().unwrap().to_string();
    state
        .purge_guard
        .replace_shared(std::collections::HashMap::from([(
            "purges/elsewhere".to_string(),
            crate::cache::Tombstone {
                target: crate::cache::PurgeTarget::Key(base_key),
                cutoff: crate::cache::PurgeCutoff {
                    start_ms: crate::cache::now_ms(),
                    writer: 7,
                },
                ended_ms: None,
            },
        )]));
    drop(held);
    let scanned = store.clone();
    let report = tokio::task::spawn_blocking(move || {
        scanned.wait_scan(
            std::time::Instant::now() + STUCK_DISK_LIMIT,
            ScanPhase::ended,
        )
    })
    .await
    .unwrap();
    assert_eq!(report.phase, ScanPhase::Done);
    assert!(store.contains(&key), "the scan indexes the copy");
    let resp = get_within(&base, &remainder, "a lookup of the covered copy").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(header(&resp, "cache-status"), "crabcrop; fwd=uri-miss");
    assert_eq!(hits.load(Ordering::SeqCst), seeded + 1);
}

/// A response's status, headers (but `date` and `x-request-id`,
/// which differ per response) and body.
async fn answered(resp: reqwest::Response) -> (StatusCode, Vec<(String, String)>, Vec<u8>) {
    let status = resp.status();
    let mut headers: Vec<(String, String)> = resp
        .headers()
        .iter()
        .filter(|(name, _)| *name != "date" && *name != "x-request-id")
        .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_string()))
        .collect();
    headers.sort();
    (status, headers, resp.bytes().await.unwrap().to_vec())
}

/// Render a key into a disk tier at a scratch directory named
/// `tag`, rewrite its entry file with `forge` as the next boot
/// finds it, and boot again over the directory (issue #803).
/// The boot scan, which reads the header alone, indexes the
/// entry; its first lookup checks the MAC, which fails, and
/// answers as a miss would, rendering from the source: the same
/// status, headers and bytes as the first render, never the
/// file's. The file is deleted and the render's copy takes its
/// place, which the next lookup serves.
async fn the_first_read_of_an_entry_that_does_not_verify_answers_as_a_miss(
    tag: &str,
    forge: impl Fn(&[u8]) -> Vec<u8>,
) {
    let dir = crate::test_support::scratch_dir(tag);
    let (src, hits) = spawn_counting_server(200, "image/png", test_png()).await;
    let remainder = format!("30x20/{src}");
    let (rendered, key) = {
        let state = Arc::new(disk_only_state(&dir, 16 * 1024 * 1024));
        let base = serve_state(&state).await;
        let resp = get_within(&base, &remainder, "a seeding render").await;
        assert_eq!(header(&resp, "cache-status"), "crabcrop; fwd=uri-miss");
        let rendered = answered(resp).await;
        assert_eq!(rendered.0, StatusCode::OK);
        let keys = state.store.as_ref().unwrap().keys();
        assert_eq!(keys.len(), 1, "{keys:?}");
        (rendered, keys[0].clone())
    };
    let file = dir.join(format!("{}.bin", crate::storage::key_stem(&key)));
    let forged = forge(&std::fs::read(&file).unwrap());
    let entry_key = crate::url::entry_key(b"disk-key-test");
    assert!(crate::storage::parse_entry(&forged, &entry_key).is_none());
    std::fs::write(&file, &forged).unwrap();
    let seeded = hits.load(Ordering::SeqCst);
    let state = Arc::new(disk_only_state(&dir, 16 * 1024 * 1024));
    let store = state.store.clone().unwrap();
    let report = store.scan_report();
    assert_eq!((report.entries, report.deleted), (1, 0), "{report:?}");
    assert!(store.contains(&key), "the boot scan indexes the entry");
    let base = serve_state(&state).await;
    let resp = get_within(&base, &remainder, "the entry's first lookup").await;
    assert_eq!(header(&resp, "cache-status"), "crabcrop; fwd=uri-miss");
    assert_eq!(answered(resp).await, rendered);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        seeded + 1,
        "rendered from the source"
    );
    let (_, image) = crate::storage::parse_entry(&std::fs::read(&file).unwrap(), &entry_key)
        .expect("the render's copy replaced the file");
    assert_eq!(image.bytes.as_ref(), rendered.2.as_slice());
    let resp = get_within(&base, &remainder, "the next lookup").await;
    assert_eq!(header(&resp, "cache-status"), "crabcrop; hit");
    assert_eq!(resp.bytes().await.unwrap().as_ref(), rendered.2.as_slice());
    assert_eq!(hits.load(Ordering::SeqCst), seeded + 1);
}

#[tokio::test]
async fn a_forged_entry_the_boot_scan_indexes_is_never_served_and_its_first_read_answers_as_a_miss()
{
    // The right header over payload bytes that are not the ones
    // its MAC covers.
    the_first_read_of_an_entry_that_does_not_verify_answers_as_a_miss("srv-scan-forged", |entry| {
        let mut forged = entry.to_vec();
        let last = forged.len() - 1;
        forged[last] ^= 0xFF;
        forged
    })
    .await;
}

#[tokio::test]
async fn an_entry_written_under_another_secret_is_never_served_and_its_first_read_answers_as_a_miss()
 {
    // The same entry, authenticated under the key of a secret
    // the server no longer has, as after a rotation.
    the_first_read_of_an_entry_that_does_not_verify_answers_as_a_miss(
        "srv-scan-other-secret",
        |entry| {
            let (key, image) =
                crate::storage::parse_entry(entry, &crate::url::entry_key(b"disk-key-test"))
                    .unwrap();
            crate::storage::serialize_entry(
                &key,
                &image,
                &crate::url::entry_key(b"an earlier disk secret"),
            )
        },
    )
    .await;
}

/// The disk tier's lines in `/metrics` that say whether its
/// work failed or waits: its errors, the deletes it failed and
/// the deletions and rewrites queued.
async fn disk_trouble(base: &str) -> Vec<String> {
    metrics_text(base)
        .await
        .lines()
        .filter(|line| {
            [
                "crabcrop_cache_tier_errors_total{tier=\"disk\"}",
                "crabcrop_cache_disk_unlinks_failed_total",
                "crabcrop_cache_disk_deletions_queued",
                "crabcrop_cache_disk_groups_behind",
            ]
            .iter()
            .any(|name| line.starts_with(name))
        })
        .map(str::to_string)
        .collect()
}

#[tokio::test]
async fn a_conditional_get_or_a_head_of_an_entry_that_does_not_verify_is_answered_from_a_render() {
    // Issue #803 review: the boot scan indexes an entry by its
    // header, ETag line included, and leaves the MAC to its first
    // lookup. A `304` comes only from a copy read and verified
    // whole, so a conditional GET naming the ETag in a header
    // whose MAC fails gets the render's `200`, never a `304` for
    // that ETag; and a HEAD reads and checks the copy as a GET
    // does, which deletes it. Neither leaves the tier's counts in
    // /metrics saying anything failed or waits.
    let dir = crate::test_support::scratch_dir("srv-scan-conditional");
    let (src, hits) = spawn_counting_server(200, "image/png", test_png()).await;
    let remainder = format!("30x20/{src}");
    let (rendered, key) = {
        let state = Arc::new(disk_only_state(&dir, 16 * 1024 * 1024));
        let base = serve_state(&state).await;
        let resp = get_within(&base, &remainder, "a seeding render").await;
        assert_eq!(header(&resp, "cache-status"), "crabcrop; fwd=uri-miss");
        let rendered = answered(resp).await;
        let keys = state.store.as_ref().unwrap().keys();
        assert_eq!(keys.len(), 1, "{keys:?}");
        (rendered, keys[0].clone())
    };
    let etag = |answer: &(StatusCode, Vec<(String, String)>, Vec<u8>)| {
        answer
            .1
            .iter()
            .find(|(name, _)| name == "etag")
            .map(|(_, value)| value.clone())
            .unwrap()
    };
    let real_etag = etag(&rendered);
    let file = dir.join(format!("{}.bin", crate::storage::key_stem(&key)));
    let entry_key = crate::url::entry_key(b"disk-key-test");
    let (_, mut image) = crate::storage::parse_entry(&std::fs::read(&file).unwrap(), &entry_key)
        .expect("the render's copy");
    let forged_etag = "\"0123456789abcdef0123456789abcdef\"";
    assert_ne!(real_etag, forged_etag);
    image.etag = forged_etag.to_string();
    let forged = crate::storage::serialize_entry(
        &key,
        &image,
        &crate::url::entry_key(b"an earlier disk secret"),
    );
    let url = |base: &str| format!("{base}/{}/{remainder}", sign(&remainder));
    // The conditional GET.
    std::fs::write(&file, &forged).unwrap();
    let seeded = hits.load(Ordering::SeqCst);
    let state = Arc::new(disk_only_state(&dir, 16 * 1024 * 1024));
    assert_eq!(state.store.as_ref().unwrap().scan_report().entries, 1);
    let base = serve_state(&state).await;
    let resp = client()
        .get(url(&base))
        .header("if-none-match", forged_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(header(&resp, "cache-status"), "crabcrop; fwd=uri-miss");
    assert_eq!(answered(resp).await, rendered);
    assert_eq!(hits.load(Ordering::SeqCst), seeded + 1);
    assert!(
        crate::storage::parse_entry(&std::fs::read(&file).unwrap(), &entry_key).is_some(),
        "the render's copy replaced the file"
    );
    // The render's own ETag is a `304` from a verified copy.
    let resp = client()
        .get(url(&base))
        .header("if-none-match", real_etag.as_str())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(header(&resp, "cache-status"), "crabcrop; hit");
    assert_eq!(disk_trouble(&base).await.len(), 4);
    for line in disk_trouble(&base).await {
        assert!(line.ends_with(" 0"), "{line}");
    }
    // The HEAD, on a fresh boot over the forged file again.
    std::fs::write(&file, &forged).unwrap();
    let seeded = hits.load(Ordering::SeqCst);
    let state = Arc::new(disk_only_state(&dir, 16 * 1024 * 1024));
    let store = state.store.clone().unwrap();
    assert_eq!(store.scan_report().entries, 1);
    let base = serve_state(&state).await;
    let resp = client()
        .head(url(&base))
        .header("if-none-match", forged_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(header(&resp, "cache-status"), "crabcrop; fwd=uri-miss");
    assert_eq!(header(&resp, "etag"), real_etag);
    assert_eq!(hits.load(Ordering::SeqCst), seeded + 1);
    let (_, image) = crate::storage::parse_entry(&std::fs::read(&file).unwrap(), &entry_key)
        .expect("the render's copy replaced the file");
    assert_eq!(image.bytes.as_ref(), rendered.2.as_slice());
    assert_eq!(store.stats().0, 1);
    for line in disk_trouble(&base).await {
        assert!(line.ends_with(" 0"), "{line}");
    }
}
