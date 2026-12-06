//! The buffer an upload body is read into, against what the
//! request is charged for it (issue #864): the buffer never holds
//! more than the charge, and a complete body is charged and held
//! at its length.

use super::*;
use crate::server::upload::{UPLOAD_FIRST_ROOM, upload_room};
use hyper::body::{Frame, SizeHint};
use std::pin::Pin;
use std::task::{Context, Poll};

/// A body whose chunks the test sends, declaring its length when
/// given one, as a request with `Content-Length` does.
struct SentBody {
    chunks: tokio::sync::mpsc::UnboundedReceiver<bytes::Bytes>,
    declared: Option<u64>,
}

impl hyper::body::Body for SentBody {
    type Data = bytes::Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        self.chunks
            .poll_recv(cx)
            .map(|chunk| chunk.map(|chunk| Ok(Frame::data(chunk))))
    }

    fn size_hint(&self) -> SizeHint {
        self.declared
            .map_or_else(SizeHint::default, SizeHint::with_exact)
    }
}

/// A body of `len` bytes in chunks of `chunk`, all sent.
fn sent_body(len: usize, chunk: usize, declared: bool) -> axum::body::Body {
    let (tx, chunks) = tokio::sync::mpsc::unbounded_channel();
    let mut sent = 0;
    while sent < len {
        let n = chunk.min(len - sent);
        tx.send(bytes::Bytes::from(vec![7u8; n])).unwrap();
        sent += n;
    }
    axum::body::Body::new(SentBody {
        chunks,
        declared: declared.then_some(len as u64),
    })
}

fn unlimited_charge() -> crate::loader::SourceCharge {
    crate::loader::SourceBudget::unlimited().charge(SOURCE_BUDGET_WAIT)
}

/// The issue's bodies, among them a byte past each power of two,
/// end holding and charged their length, in chunks of 16 or 64 KiB,
/// with a declared length or none. Before, the buffer kept the room
/// `Vec` doubling left it, up to twice the charge.
#[tokio::test]
async fn an_upload_body_ends_holding_and_charged_its_length() {
    const CAP: usize = 10 * 1024 * 1024;
    for len in [
        100_000, 600_000, 1_048_577, 2_097_153, 3_000_000, 4_194_305, 6_000_000,
    ] {
        for chunk in [16 * 1024, 64 * 1024] {
            for declared in [false, true] {
                let charge = unlimited_charge();
                let body = sent_body(len, chunk, declared);
                let read = read_upload_body(body, CAP, &charge).await.unwrap();
                let case = format!("{len} bytes in chunks of {chunk}, declared: {declared}");
                assert_eq!(read.len(), len, "{case}");
                assert_eq!(read.capacity(), len, "{case}");
                assert_eq!(charge.bytes(), len, "{case}");
            }
        }
    }
}

/// While a body arrives, its charge is the room its buffer has
/// taken: 256 KiB, then twice that each time the buffer fills, and
/// for a body that declares its length, never more than that
/// length. The charge is read after each chunk.
#[tokio::test]
async fn an_upload_body_is_charged_the_room_its_buffer_takes() {
    const CAP: usize = 10 * 1024 * 1024;
    const LEN: usize = 3_000_000;
    const CHUNK: usize = 64 * 1024;
    for declared in [true, false] {
        let charge = unlimited_charge();
        let (tx, chunks) = tokio::sync::mpsc::unbounded_channel();
        let body = axum::body::Body::new(SentBody {
            chunks,
            declared: declared.then_some(LEN as u64),
        });
        let read = read_upload_body(body, CAP, &charge);
        let charge = &charge;
        let send = async move {
            let mut seen = Vec::new();
            let mut sent = 0;
            while sent < LEN {
                let n = CHUNK.min(LEN - sent);
                tx.send(bytes::Bytes::from(vec![7u8; n])).unwrap();
                sent += n;
                // The read takes the chunk before this resumes.
                for _ in 0..4 {
                    tokio::task::yield_now().await;
                }
                seen.push((sent, charge.bytes()));
            }
            seen
        };
        let (read, seen) = tokio::join!(read, send);
        assert_eq!(read.unwrap().len(), LEN);
        let last = if declared { LEN } else { 4 * 1024 * 1024 };
        let rooms = [256 * 1024, 512 * 1024, 1024 * 1024, 2 * 1024 * 1024, last];
        for (sent, held) in seen {
            let room = *rooms.iter().find(|&&room| room >= sent).unwrap();
            assert_eq!(held, room, "{sent} bytes sent, declared: {declared}");
        }
        assert_eq!(charge.bytes(), LEN);
    }
}

/// The room a buffer takes covers what has arrived, doubles what
/// it held, from 256 KiB, and stops at the limit (a declared
/// length, or the cap) unless the body has passed it; so a body
/// that declares its length grows its buffer at most a few dozen
/// times, and ends with a buffer of that length.
#[test]
fn the_room_an_upload_buffer_takes_doubles_to_its_limit() {
    assert_eq!(upload_room(0, 1, 100), 100);
    assert_eq!(upload_room(0, 1, 1 << 30), UPLOAD_FIRST_ROOM);
    assert_eq!(
        upload_room(0, UPLOAD_FIRST_ROOM + 1, 1 << 30),
        UPLOAD_FIRST_ROOM + 1
    );
    assert_eq!(upload_room(1 << 20, (1 << 20) + 1, 1 << 30), 2 << 20);
    assert_eq!(upload_room(1 << 20, (1 << 20) + 1, 3 << 20), 2 << 20);
    assert_eq!(upload_room(2 << 20, (2 << 20) + 1, 3 << 20), 3 << 20);
    // A body that runs past its declared length takes what it has.
    assert_eq!(upload_room(3 << 20, (3 << 20) + 5, 3 << 20), (3 << 20) + 5);
    // A body at the largest cap, 1 GiB, declared, in chunks of
    // 16 KiB.
    let limit = 1 << 30;
    let (mut capacity, mut received, mut grown) = (0, 0, 0);
    while received < limit {
        received += 16 * 1024;
        if received > capacity {
            let room = upload_room(capacity, received, limit);
            assert!(room >= received && room <= limit.max(received));
            capacity = room;
            grown += 1;
        }
    }
    assert_eq!(capacity, limit);
    assert_eq!(grown, 13);
}
