//! Bounded frame-reader tests: delimiter splits, BOM, coalesced frames,
//! network-split UTF-8, cumulative caps, clean tails and transport errors.

use std::collections::VecDeque;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use bytes::Bytes;
use futures_util::StreamExt;

use super::{FrameReadError, FrameReader, SourceFrame, SourceFrameKind};
use crate::types::SseBodyStream;

fn stream_chunks(chunks: Vec<Bytes>) -> SseBodyStream {
    let items: Vec<Result<Bytes, reqwest::Error>> = chunks.into_iter().map(Ok).collect();
    futures_util::stream::iter(items).boxed()
}

async fn collect_frames(reader: &mut FrameReader) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(frame) = reader.next_frame().await.expect("frame read") {
        out.extend_from_slice(&frame.continuation);
        out.extend_from_slice(&frame.bytes);
    }
    out
}

#[tokio::test]
async fn returns_first_frame_without_polling_eof() {
    let polls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&polls);
    let chunks = VecDeque::from([Bytes::from_static(b"data: one\n\npartial")]);
    let source: SseBodyStream = futures_util::stream::unfold(
        (chunks, counter),
        |(mut chunks, counter)| async move {
            counter.fetch_add(1, Ordering::SeqCst);
            chunks
                .pop_front()
                .map(|chunk| (Ok::<_, reqwest::Error>(chunk), (chunks, counter)))
        },
    )
    .boxed();
    let mut reader = FrameReader::new(source, 1024);

    let frame = reader.next_frame().await.expect("read").expect("frame");
    assert_eq!(frame.kind, SourceFrameKind::Complete);
    assert_eq!(&frame.bytes[..], b"data: one\n\n");
    assert_eq!(polls.load(Ordering::SeqCst), 1, "no EOF poll after a complete frame");
}

#[tokio::test]
async fn every_delimiter_split_returns_the_complete_frame() {
    let event = b"data: {\"x\":1}";
    for terminator in [b"\n\n".as_slice(), b"\r\n\r\n", b"\r\r"] {
        let mut full = event.to_vec();
        full.extend_from_slice(terminator);
        for split in 0..=full.len() {
            let chunks = vec![
                Bytes::copy_from_slice(&full[..split]),
                Bytes::copy_from_slice(&full[split..]),
            ];
            let mut reader = FrameReader::new(stream_chunks(chunks), 1024);
            let first = reader.next_frame().await.expect("read").expect("frame");
            assert_eq!(
                first.kind,
                SourceFrameKind::Complete,
                "terminator {terminator:?} split {split}"
            );
            let mut collected = first.bytes.to_vec();
            collected.extend(collect_frames(&mut reader).await);
            assert_eq!(collected, full, "terminator {terminator:?} split {split}");
        }
    }
}

#[tokio::test]
async fn initial_bom_stays_in_the_first_frame() {
    let full = "\u{feff}data: {\"x\":1}\n\n".as_bytes();
    let mut reader = FrameReader::new(stream_chunks(vec![Bytes::copy_from_slice(full)]), 1024);
    let frame = reader.next_frame().await.expect("read").expect("frame");
    assert_eq!(frame.start, 0);
    assert_eq!(frame.kind, SourceFrameKind::Complete);
    assert_eq!(&frame.bytes[..], full);
}

#[tokio::test]
async fn coalesced_frames_report_absolute_starts() {
    let first = b"data: one\n\n";
    let second = b"data: two\r\n\r\n";
    let mut chunk = first.to_vec();
    chunk.extend_from_slice(second);
    let mut reader = FrameReader::new(stream_chunks(vec![Bytes::from(chunk)]), 1024);

    let frame = reader.next_frame().await.expect("read").expect("first");
    assert_eq!(frame.start, 0);
    assert_eq!(&frame.bytes[..], first);
    let frame = reader.next_frame().await.expect("read").expect("second");
    assert_eq!(frame.start, first.len());
    assert_eq!(&frame.bytes[..], second);
    assert!(reader.next_frame().await.expect("read").is_none());
}

#[tokio::test]
async fn network_split_utf8_is_preserved() {
    let chunks = vec![
        Bytes::from_static(b"data: {\"t\":\"caf\xc3"),
        Bytes::from_static(b"\xa9\"}\n\n"),
    ];
    let mut reader = FrameReader::new(stream_chunks(chunks), 1024);
    let frame = reader.next_frame().await.expect("read").expect("frame");
    assert_eq!(&frame.bytes[..], b"data: {\"t\":\"caf\xc3\xa9\"}\n\n");
}

#[tokio::test]
async fn exact_cap_is_admitted_and_cap_plus_one_is_rejected() {
    let max = 64usize;
    let payload_len = max - "data: ".len() - 2;
    let frame = format!("data: {}\n\n", "x".repeat(payload_len));
    assert_eq!(frame.len(), max);

    let mut reader =
        FrameReader::new(stream_chunks(vec![Bytes::from(frame.clone())]), max);
    let read = reader.next_frame().await.expect("read").expect("frame");
    assert_eq!(read.bytes.len(), max);

    let over = format!("data: {}\n\n", "x".repeat(payload_len + 1));
    assert_eq!(over.len(), max + 1);
    let mut reader = FrameReader::new(stream_chunks(vec![Bytes::from(over)]), max);
    assert!(matches!(reader.next_frame().await, Err(FrameReadError::InputLimit)));
}

#[tokio::test]
async fn coalesced_frame_before_over_limit_is_delivered() {
    let first = b"data: one\n\n";
    let second = b"data: two\n\n";
    let max = first.len() + 5;
    let mut chunk = first.to_vec();
    chunk.extend_from_slice(second);
    let mut reader = FrameReader::new(stream_chunks(vec![Bytes::from(chunk)]), max);

    let frame = reader.next_frame().await.expect("read").expect("frame");
    assert_eq!(&frame.bytes[..], first);
    assert!(matches!(reader.next_frame().await, Err(FrameReadError::InputLimit)));
}

#[tokio::test]
async fn clean_unterminated_tail_is_returned_once_at_eof() {
    let tail = b"data: {\"x\":1}";
    let mut reader =
        FrameReader::new(stream_chunks(vec![Bytes::from_static(tail)]), 1024);
    let frame = reader.next_frame().await.expect("read").expect("tail");
    assert_eq!(frame.start, 0);
    assert_eq!(frame.kind, SourceFrameKind::CleanEofTail);
    assert_eq!(&frame.bytes[..], tail);
    assert!(reader.next_frame().await.expect("read").is_none());
}

#[tokio::test]
async fn transport_error_with_unfinished_tail_is_reported() {
    let error = reqwest::Client::new()
        .get("not a url")
        .send()
        .await
        .expect_err("invalid URL must fail before transport");
    let items: Vec<Result<Bytes, reqwest::Error>> =
        vec![Ok(Bytes::from_static(b"data: partial")), Err(error)];
    let source: SseBodyStream = futures_util::stream::iter(items).boxed();
    let mut reader = FrameReader::new(source, 1024);
    assert!(matches!(reader.next_frame().await, Err(FrameReadError::Transport(_))));
}

#[tokio::test]
async fn empty_source_ends_immediately() {
    let mut reader = FrameReader::new(stream_chunks(Vec::new()), 1024);
    assert!(reader.next_frame().await.expect("read").is_none());
}

#[tokio::test]
async fn bytes_beyond_the_cap_after_a_frame_are_rejected() {
    let frame = b"data: ok\n\n";
    let mut reader =
        FrameReader::new(stream_chunks(vec![Bytes::from_static(frame)]), frame.len());
    assert!(reader.next_frame().await.expect("read").is_some());
    assert!(reader.next_frame().await.expect("read").is_none());

    let mut chunk = frame.to_vec();
    chunk.push(b'x');
    let mut reader = FrameReader::new(stream_chunks(vec![Bytes::from(chunk)]), frame.len());
    assert!(reader.next_frame().await.expect("read").is_some());
    assert!(matches!(reader.next_frame().await, Err(FrameReadError::InputLimit)));
}

#[tokio::test]
async fn cr_at_chunk_end_is_delivered_before_the_optional_lf() {
    let polls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&polls);
    let chunks = VecDeque::from([
        Bytes::from_static(b"data: x\r\n\r"),
        Bytes::from_static(b"\n"),
    ]);
    let source: SseBodyStream = futures_util::stream::unfold(
        (chunks, counter),
        |(mut chunks, counter)| async move {
            counter.fetch_add(1, Ordering::SeqCst);
            chunks
                .pop_front()
                .map(|chunk| (Ok::<_, reqwest::Error>(chunk), (chunks, counter)))
        },
    )
    .boxed();
    let mut reader = FrameReader::new(source, 1024);

    let frame = reader.next_frame().await.expect("read").expect("frame");
    assert_eq!(frame.kind, SourceFrameKind::Complete);
    assert_eq!(&frame.bytes[..], b"data: x\r\n\r");
    assert_eq!(polls.load(Ordering::SeqCst), 1, "the CR boundary is delivered immediately");

    let rest = collect_frames(&mut reader).await;
    assert_eq!(rest, b"\n", "the optional LF stays in wire order after the frame");
}

#[tokio::test]
async fn byte_by_byte_chunks_reach_the_boundary_without_rescanning_away() {
    let full = b"data: {\"x\":1}\n\n";
    let chunks = full.iter().map(|byte| Bytes::from(vec![*byte])).collect();
    let mut reader = FrameReader::new(stream_chunks(chunks), 1024);
    let frame = reader.next_frame().await.expect("read").expect("frame");
    assert_eq!(frame.kind, SourceFrameKind::Complete);
    assert_eq!(&frame.bytes[..], full);
    assert!(reader.next_frame().await.expect("read").is_none());
}

#[test]
fn source_frame_debug_reports_lengths_not_provider_bytes() {
    let frame = SourceFrame {
        bytes: Bytes::from_static(b"data: secret-provider-payload\n\n"),
        start: 7,
        kind: SourceFrameKind::Complete,
        continuation: Bytes::from_static(b"\n"),
    };
    let debug = format!("{frame:?}");
    assert!(debug.contains("bytes_len"));
    assert!(debug.contains("continuation_len"));
    assert!(!debug.contains("secret-provider-payload"));
}

#[test]
fn boundary_scan_reuses_the_retained_cursor() {
    let mut reader = FrameReader::new(stream_chunks(Vec::new()), 1024);
    let first = Bytes::from_static(b"data: partial");
    reader.absorb(first.clone());
    assert!(reader.take_complete_frame().is_none());
    let scanned = reader.scanned;
    assert_eq!(scanned, first.len(), "the cursor advances over a boundary-free prefix");
    assert_eq!(reader.scanned_bytes, first.len());

    let second = Bytes::from_static(b" more");
    reader.absorb(second.clone());
    assert_eq!(reader.scanned, scanned, "a new chunk must retain the old cursor");
    assert!(reader.take_complete_frame().is_none());
    assert_eq!(
        reader.scanned_bytes,
        first.len() + second.len(),
        "the retained prefix is not rescanned"
    );
}

#[tokio::test]
async fn cap_is_cumulative_across_frames() {
    let first = b"data: one\n\n";
    let second = b"data: two\n\n";
    let max = first.len() + 2;
    let mut reader = FrameReader::new(
        stream_chunks(vec![
            Bytes::from_static(first),
            Bytes::from_static(second),
        ]),
        max,
    );
    assert!(reader.next_frame().await.expect("read").is_some());
    assert!(matches!(reader.next_frame().await, Err(FrameReadError::InputLimit)));
}

#[tokio::test]
async fn cr_continuation_is_excluded_from_the_next_frame() {
    let chunks = vec![
        Bytes::from_static(b"data: one\r\n\r"),
        Bytes::from_static(b"\ndata: two\n\n"),
    ];
    let mut reader = FrameReader::new(stream_chunks(chunks), 1024);

    let first = reader.next_frame().await.expect("read").expect("first");
    assert_eq!(first.start, 0);
    assert_eq!(&first.bytes[..], b"data: one\r\n\r");
    assert!(first.continuation.is_empty());

    let second = reader.next_frame().await.expect("read").expect("second");
    assert_eq!(&second.continuation[..], b"\n");
    assert_eq!(second.start, first.bytes.len() + 1);
    assert_eq!(&second.bytes[..], b"data: two\n\n");

    let mut reassembled = first.bytes.to_vec();
    reassembled.extend_from_slice(&second.continuation);
    reassembled.extend_from_slice(&second.bytes);
    assert_eq!(reassembled, b"data: one\r\n\r\ndata: two\n\n");
}
