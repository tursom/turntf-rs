use std::future::pending;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::time::timeout;
use turntf::{
    is_stream_frame, new_stream_id, unmarshal_stream_frame, Error, Result, StreamConn, StreamFrame,
    StreamFrameKind as Kind, StreamId, StreamMux, StreamMuxConfig, StreamReceiverState,
    StreamSenderState, DEFAULT_STREAM_MAX_FRAME, DEFAULT_STREAM_WINDOW,
};

const ID: StreamId = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
const SHORT: Duration = Duration::from_millis(20);
const LIMIT: Duration = Duration::from_secs(3);

fn data(epoch: u64, offset: u64, payload: &[u8]) -> StreamFrame {
    StreamFrame {
        offset,
        payload: payload.to_vec(),
        ..StreamFrame::new(ID, Kind::Data, epoch)
    }
}

#[test]
fn binary_matches_go_header_and_kind_numbers() {
    for (i, kind) in [
        Kind::Open,
        Kind::OpenAck,
        Kind::Resume,
        Kind::Data,
        Kind::Ack,
        Kind::Close,
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(kind as u32, i as u32 + 1);
        assert_eq!(Kind::try_from(kind as u32).unwrap(), kind);
    }
    for value in [0, 7, 257, u32::MAX] {
        assert!(Kind::try_from(value).is_err());
    }
    let mut frame = data(3, 17, b"payload");
    frame.window = 4096;
    let mut wire = b"TTS\x01\x04".to_vec();
    wire.extend(ID);
    wire.extend([
        0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 17, 0, 0, 0, 0, 0, 0, 16, 0, 0, 0, 0, 7,
    ]);
    wire.extend(b"payload");
    assert_eq!(frame.marshal_binary().unwrap(), wire);
    assert_eq!(unmarshal_stream_frame(&wire).unwrap(), frame);
    assert!(is_stream_frame(&wire[..4]));
    assert!(!is_stream_frame(&wire[..3]));
    assert_ne!(new_stream_id().unwrap(), new_stream_id().unwrap());
}

#[test]
fn binary_rejects_malformed_lengths_and_trailing_data() {
    let mut wire = data(1, 0, b"x").marshal_binary().unwrap();
    for len in 0..wire.len() {
        assert!(unmarshal_stream_frame(&wire[..len]).is_err());
    }
    for byte in [0, 3, 4, 45] {
        wire[byte] ^= 0xff;
        assert!(unmarshal_stream_frame(&wire).is_err());
        wire[byte] ^= 0xff;
    }
    wire.push(0);
    assert!(unmarshal_stream_frame(&wire).is_err());
    let mut frame = data(u64::MAX, u64::MAX, &vec![9; DEFAULT_STREAM_MAX_FRAME]);
    let mut wire = frame.marshal_binary().unwrap();
    assert_eq!(unmarshal_stream_frame(&wire).unwrap(), frame);
    frame.payload.push(0);
    assert!(frame.marshal_binary().is_err());
    wire.push(0);
    wire[45..49].copy_from_slice(&(frame.payload.len() as u32).to_be_bytes());
    assert!(unmarshal_stream_frame(&wire).is_err());
}

#[test]
fn sender_bounds_credit_and_trims_partial_frame_on_resume() {
    let mut tx = StreamSenderState::new(ID, 1, 5);
    assert!(tx.data(b"").is_err());
    assert!(tx.data(&vec![0; DEFAULT_STREAM_MAX_FRAME + 1]).is_err());
    let mut first = tx.data(b"abc").unwrap();
    first.payload.fill(0);
    assert!(tx.data(b"def").is_err());
    tx.acknowledge(1, 1, 8).unwrap();
    assert_eq!(tx.data(b"def").unwrap().offset, 3);
    assert!(tx.acknowledge(1, 0, 8).is_err());
    assert!(tx.acknowledge(2, 1, 8).is_err());
    assert!(tx.resume(2, 7).is_err());
    assert!(tx.resume(1, 1).is_err());
    assert_eq!(tx.snapshot(), (1, 6, 1, 8));
    assert_eq!(
        tx.resume(2, 2).unwrap(),
        [data(2, 2, b"c"), data(2, 3, b"def")]
    );
    tx.acknowledge(2, 4, 0).unwrap();
    assert_eq!(tx.resume(3, 4).unwrap(), [data(3, 4, b"ef")]);
    assert!(tx.resume(4, 6).unwrap().is_empty());
}

#[test]
fn receiver_deduplicates_and_preserves_offset_after_lost_ack() {
    let mut rx = StreamReceiverState::new(ID, 1, 0);
    assert_eq!(rx.snapshot(), (1, 0, DEFAULT_STREAM_WINDOW));
    assert!(rx.accept(&data(1, 1, b"gap")).is_err());
    assert!(rx.accept(&StreamFrame::new(ID, Kind::Ack, 1)).is_err());
    assert!(rx
        .accept(&StreamFrame {
            id: [7; 16],
            ..data(1, 0, b"x")
        })
        .is_err());
    rx.accept(&data(1, 0, b"abcdef")).unwrap();
    let (bytes, ack) = rx.accept(&data(1, 3, b"defghi")).unwrap();
    assert_eq!(bytes, b"ghi");
    assert_eq!((ack.kind, ack.offset), (Kind::Ack, 9));
    assert!(rx.accept(&data(1, 0, b"abc")).unwrap().0.is_empty());
    assert!(rx.resume(2, 10).is_err());
    assert_eq!(rx.resume(2, 6).unwrap().offset, 9);
    assert!(rx.accept(&data(1, 9, b"old")).is_err());
    assert_eq!(rx.accept(&data(2, 9, b"new")).unwrap().1.offset, 12);
    assert!(StreamReceiverState::new(ID, 1, 4)
        .accept(&data(1, 0, b"12345"))
        .is_err());
}

// 同步回送到对端，并允许在任意方向注入错误或模拟丢帧。弱引用避免回调形成环。
struct Pair {
    a: Arc<StreamMux>,
    b: StreamMux,
}

impl Pair {
    fn new(
        cfg: StreamMuxConfig,
        pass: impl Fn(bool, &StreamFrame) -> Result<bool> + Send + Sync + 'static,
    ) -> Self {
        let pass = Arc::new(pass);
        let forward = pass.clone();
        let peer = Arc::new(OnceLock::<StreamMux>::new());
        let remote = peer.clone();
        let a = Arc::new(
            StreamMux::new(
                move |f| {
                    let peer = remote.get().unwrap().clone();
                    let send = forward(true, &f);
                    async move {
                        if send? {
                            peer.handle_frame(f).await?;
                        }
                        Ok(())
                    }
                },
                cfg,
            )
            .unwrap(),
        );
        let weak = Arc::downgrade(&a);
        let b = StreamMux::new(
            move |f| {
                let peer = weak.upgrade().unwrap();
                let send = pass(false, &f);
                async move {
                    if send? {
                        peer.handle_frame(f).await?;
                    }
                    Ok(())
                }
            },
            cfg,
        )
        .unwrap();
        assert!(peer.set(b.clone()).is_ok());
        Self { a, b }
    }

    async fn open(&self) -> (StreamConn, StreamConn) {
        timeout(LIMIT, async {
            let out = self.a.dial_id(ID).await.unwrap();
            let input = self.b.accept().await.unwrap();
            assert_eq!(out.id(), input.id());
            (out, input)
        })
        .await
        .unwrap()
    }
}

async fn read_n(conn: &StreamConn, n: usize) -> Vec<u8> {
    let mut buf = vec![0; n];
    let mut pos = 0;
    while pos < n {
        let len = conn.read(&mut buf[pos..]).await.unwrap();
        assert_ne!(len, 0);
        pos += len;
    }
    buf
}

#[tokio::test]
async fn directions_resume_independently_and_stale_close_cannot_end_stream() {
    let pair = Pair::new(Default::default(), |_, _| Ok(true));
    let (a, b) = pair.open().await;
    timeout(LIMIT, async {
        let (x, y) = tokio::join!(a.resume(), b.resume());
        x.unwrap();
        y.unwrap();
        a.resume().await.unwrap();
        assert!(pair
            .b
            .handle_frame(StreamFrame::new(ID, Kind::Close, 2))
            .await
            .is_err());
        a.write(b"ping").await.unwrap();
        b.write(b"pong").await.unwrap();
        assert_eq!(read_n(&b, 4).await, b"ping");
        a.close().await.unwrap();
        a.close().await.unwrap();
        assert_eq!(read_n(&a, 4).await, b"pong");
        assert!(a.read(&mut [0]).await.is_err());
        assert_eq!(b.read(&mut [0]).await.unwrap(), 0);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn full_window_blocks_until_read_and_duplicates_consume_no_credit() {
    let pair = Pair::new(
        StreamMuxConfig {
            window: 4,
            max_frame_size: 4,
            ..Default::default()
        },
        |_, _| Ok(true),
    );
    let (a, b) = pair.open().await;
    let write = a.write(b"abcdefgh");
    tokio::pin!(write);
    assert!(timeout(SHORT, &mut write).await.is_err());
    pair.b.handle_frame(data(1, 0, b"abcd")).await.unwrap();
    assert!(pair.b.handle_frame(data(1, 3, b"de")).await.is_err());
    assert_eq!(read_n(&b, 4).await, b"abcd");
    assert_eq!(timeout(LIMIT, write).await.unwrap().unwrap(), 8);
    assert_eq!(read_n(&b, 4).await, b"efgh");
}

#[tokio::test]
async fn failed_write_reports_pending_prefix_and_replays_only_unacknowledged_bytes() {
    let fail = AtomicBool::new(true);
    let pair = Pair::new(
        StreamMuxConfig {
            max_frame_size: 3,
            ..Default::default()
        },
        move |_, f| {
            if f.kind == Kind::Data && f.offset == 3 && fail.swap(false, Ordering::SeqCst) {
                return Err(Error::connection("send", "path down"));
            }
            Ok(true)
        },
    );
    let (a, b) = pair.open().await;
    let mut written = 0;
    let payload = b"abcdefgh";
    assert_eq!(
        a.write_with_progress(payload, &mut written)
            .await
            .unwrap_err(),
        Error::connection("send", "path down")
    );
    assert_eq!(written, 6);
    a.resume().await.unwrap();
    a.write(&payload[written..]).await.unwrap();
    assert_eq!(timeout(LIMIT, read_n(&b, 8)).await.unwrap(), payload);
}

#[tokio::test]
async fn resume_unblocks_stalled_writer_after_lost_data_and_credit_acks() {
    let sent = Arc::new(AtomicUsize::new(0));
    let count = sent.clone();
    let pair = Pair::new(
        StreamMuxConfig {
            window: 3,
            ..Default::default()
        },
        move |forward, f| {
            if f.kind == Kind::Data {
                count.fetch_add(1, Ordering::SeqCst);
            }
            Ok(forward || f.kind != Kind::Ack || f.epoch != 1)
        },
    );
    let (a, b) = pair.open().await;
    let write = a.write(b"abcdef");
    tokio::pin!(write);
    assert!(timeout(SHORT, &mut write).await.is_err());
    assert_eq!(read_n(&b, 3).await, b"abc");
    timeout(LIMIT, a.resume()).await.unwrap().unwrap();
    timeout(LIMIT, write).await.unwrap().unwrap();
    assert_eq!(read_n(&b, 3).await, b"def");
    assert_eq!(sent.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn timed_out_resume_retries_with_new_epoch_and_rejects_late_ack() {
    let pair = Pair::new(Default::default(), |_, f| {
        Ok(f.kind != Kind::Ack || f.epoch != 2)
    });
    let (a, b) = pair.open().await;
    assert!(timeout(SHORT, a.resume()).await.is_err());
    assert!(a.write(b"x").await.is_err());
    timeout(LIMIT, a.resume()).await.unwrap().unwrap();
    assert!(pair
        .a
        .handle_frame(StreamFrame::new(ID, Kind::Ack, 2))
        .await
        .is_err());
    a.write(b"x").await.unwrap();
    assert_eq!(read_n(&b, 1).await, b"x");
}

#[tokio::test]
async fn cancelled_handshakes_release_registration_even_inside_callback() {
    let mux = StreamMux::new(
        |f| async move {
            if f.kind == Kind::OpenAck {
                pending::<()>().await;
            }
            Ok(())
        },
        Default::default(),
    )
    .unwrap();
    assert!(timeout(SHORT, mux.dial_id(ID)).await.is_err());
    assert!(mux
        .handle_frame(StreamFrame::new(ID, Kind::Ack, 1))
        .await
        .is_err());
    assert!(
        timeout(SHORT, mux.handle_frame(StreamFrame::new(ID, Kind::Open, 1)))
            .await
            .is_err()
    );
    assert!(timeout(SHORT, mux.dial_id(ID)).await.is_err());
    assert!(timeout(SHORT, mux.accept()).await.is_err());
}

#[tokio::test]
async fn cancelled_data_send_retains_progress_and_mux_close_releases_waiters() {
    let mux = StreamMux::new(
        |f| async move {
            if f.kind == Kind::Data {
                pending::<()>().await;
            }
            Ok(())
        },
        Default::default(),
    )
    .unwrap();
    mux.handle_frame(StreamFrame::new(ID, Kind::Open, 1))
        .await
        .unwrap();
    let conn = mux.accept().await.unwrap();
    let mut written = 0;
    assert!(
        timeout(SHORT, conn.write_with_progress(b"abc", &mut written))
            .await
            .is_err()
    );
    assert_eq!(written, 3);
    let mut buf = [0];
    let waiting =
        async { tokio::join!(conn.resume(), conn.read(&mut buf), mux.accept(), mux.dial()) };
    tokio::pin!(waiting);
    assert!(timeout(SHORT, &mut waiting).await.is_err());
    mux.close().await.unwrap();
    mux.close().await.unwrap();
    let (r, read, accept, dial) = timeout(LIMIT, waiting).await.unwrap();
    assert!(r.is_err() && read.is_err() && accept.is_err() && dial.is_err());
    assert!(mux
        .handle_frame(StreamFrame::new(ID, Kind::Open, 1))
        .await
        .is_err());
}

#[tokio::test]
async fn backlog_rejects_overflow_and_duplicate_open_is_not_queued_twice() {
    let frames = Arc::new(Mutex::new(Vec::new()));
    let captured = frames.clone();
    let mux = StreamMux::new(
        move |f| {
            captured.lock().unwrap().push(f.kind);
            async { Ok(()) }
        },
        StreamMuxConfig {
            accept_backlog: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let first = StreamFrame::new(ID, Kind::Open, 1);
    let other = StreamFrame::new([9; 16], Kind::Open, 1);
    mux.handle_frame(first.clone()).await.unwrap();
    mux.handle_frame(first).await.unwrap();
    assert!(mux.handle_frame(other.clone()).await.is_err());
    assert_eq!(
        *frames.lock().unwrap(),
        [Kind::OpenAck, Kind::OpenAck, Kind::OpenAck, Kind::Close]
    );
    assert_eq!(mux.accept().await.unwrap().id(), ID);
    assert!(mux.dial_id(ID).await.is_err());
    mux.handle_frame(other.clone()).await.unwrap();
    assert_eq!(mux.accept().await.unwrap().id(), other.id);
}

#[tokio::test]
async fn mux_rejects_invalid_control_data_and_config() {
    for config in [
        StreamMuxConfig {
            window: u64::MAX,
            ..Default::default()
        },
        StreamMuxConfig {
            max_frame_size: DEFAULT_STREAM_MAX_FRAME + 1,
            ..Default::default()
        },
    ] {
        assert!(StreamMux::new(|_| async { Ok(()) }, config).is_err());
    }
    let mux = StreamMux::new(
        |_| async { Ok(()) },
        StreamMuxConfig {
            max_frame_size: 2,
            ..Default::default()
        },
    )
    .unwrap();
    mux.handle_frame(StreamFrame::new(ID, Kind::Close, 1))
        .await
        .unwrap();
    assert!(mux
        .handle_frame(StreamFrame::new(ID, Kind::Open, 0))
        .await
        .is_err());
    mux.handle_frame(StreamFrame::new(ID, Kind::Open, 1))
        .await
        .unwrap();
    assert!(mux.handle_frame(data(1, 0, b"")).await.is_err());
    assert!(mux.handle_frame(data(1, 0, b"abc")).await.is_err());
    assert!(mux
        .handle_frame(StreamFrame {
            kind: Kind::Ack,
            ..data(1, 0, b"x")
        })
        .await
        .is_err());
}

#[tokio::test]
async fn remote_close_wakes_reader_and_zero_credit_writer() {
    let pair = Pair::new(
        StreamMuxConfig {
            window: 1,
            ..Default::default()
        },
        |_, _| Ok(true),
    );
    let (a, b) = pair.open().await;
    a.write(b"x").await.unwrap();
    let mut buf = [0];
    let waiting = async { tokio::join!(a.read(&mut buf), a.write(b"y")) };
    tokio::pin!(waiting);
    assert!(timeout(SHORT, &mut waiting).await.is_err());
    b.close().await.unwrap();
    let (read, write) = timeout(LIMIT, waiting).await.unwrap();
    assert_eq!(read.unwrap(), 0);
    assert!(write.is_err());
}

#[tokio::test]
async fn credit_update_error_preserves_consumed_bytes_and_progress() {
    let fail = AtomicBool::new(true);
    let pair = Pair::new(Default::default(), move |_, f| {
        if f.kind == Kind::Ack
            && f.window == DEFAULT_STREAM_WINDOW - 1
            && fail.swap(false, Ordering::SeqCst)
        {
            return Err(Error::connection("ack", "path down"));
        }
        Ok(true)
    });
    let (a, b) = pair.open().await;
    a.write(b"abc").await.unwrap();
    let mut buf = [0; 2];
    let mut n = 0;
    assert_eq!(
        b.read_with_progress(&mut buf, &mut n).await.unwrap_err(),
        Error::connection("ack", "path down")
    );
    assert_eq!(&buf[..n], b"ab");
    assert_eq!(read_n(&b, 1).await, b"c");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_writers_preserve_call_boundaries_across_split_frames() {
    let pair = Pair::new(
        StreamMuxConfig {
            window: 67,
            max_frame_size: 7,
            ..Default::default()
        },
        |_, _| Ok(true),
    );
    let (a, b) = pair.open().await;
    timeout(LIMIT, async {
        let mut tasks = Vec::new();
        for byte in 0..8 {
            let conn = a.clone();
            tasks.push(tokio::spawn(async move {
                for _ in 0..40 {
                    assert_eq!(conn.write(&[byte; 17]).await.unwrap(), 17);
                }
            }));
        }
        let buf = read_n(&b, 8 * 40 * 17).await;
        for task in tasks {
            task.await.unwrap();
        }
        let mut counts = [0; 8];
        for block in buf.as_chunks::<17>().0 {
            assert_eq!(*block, [block[0]; 17]);
            counts[block[0] as usize] += 1;
        }
        assert_eq!(counts, [40; 8]);
    })
    .await
    .unwrap();
}
