use super::*;
use crate::{hashed_password, StreamFrameKind};

fn client() -> Client {
    Client::new(Config::new_with_login_name(
        "http://localhost",
        "alice",
        hashed_password("test"),
    ))
    .unwrap()
}

fn transport() -> (Transport, mpsc::Receiver<Outbound>) {
    let (writes, queue) = mpsc::channel(4);
    let (invalidate, _) = mpsc::channel(1);
    (Transport { writes, invalidate }, queue)
}

fn ping(request_id: u64) -> proto::ClientEnvelope {
    proto::ClientEnvelope {
        body: Some(proto::client_envelope::Body::Ping(proto::Ping {
            request_id,
        })),
    }
}

#[tokio::test]
async fn relay_is_shared_across_client_handles_without_a_reference_cycle() {
    let client = client();
    let weak = Arc::downgrade(&client.inner);
    let clone = client.clone();
    let (a, b) = tokio::join!(client.relay(), clone.relay());
    assert!(std::ptr::eq(
        client.relay.get().unwrap(),
        clone.relay.get().unwrap()
    ));
    drop((a, b, client, clone));
    assert!(weak.upgrade().is_none());
}

#[tokio::test]
async fn failed_write_drops_queued_frames_and_rolls_back_tracking() {
    let client = client();
    let inner = &client.inner;
    let (old, queue) = transport();
    let frame = StreamFrame::new([7; 16], StreamFrameKind::Open, 1);
    let metadata = StreamSendMetadata::new(
        UserRef {
            node_id: 1,
            user_id: 2,
        },
        None,
        &frame,
    )
    .unwrap();
    let first = inner.write(
        &old,
        stream_request_to_proto(1, &metadata, frame),
        Some((1, metadata)),
    );
    let second = inner.write(&old, ping(2), None);
    let sink = Box::pin(futures_util::sink::unfold((), |(), _: WsMessage| async {
        Err::<(), _>("broken pipe")
    }));
    let (first, second, writer) =
        tokio::join!(biased; first, second, inner.write_loop(sink, queue));
    assert!(matches!(first, Err(Error::Connection(_))));
    assert_eq!(writer, first);
    assert!(inner.stream_pending.lock().unwrap().is_empty());
    assert!(matches!(second, Err(Error::Disconnected(_))));

    let (new, mut next) = transport();
    inner.state.lock().await.active = Some((new, LoginInfo::default()));
    assert!(matches!(
        inner.write(&old, ping(3), None).await,
        Err(Error::Disconnected(_))
    ));
    assert!(next.try_recv().is_err());
}

#[tokio::test]
async fn cancelled_rpc_removes_pending_and_skips_queued_write() {
    let client = client();
    let inner = &client.inner;
    let (transport, queue) = transport();
    let mut rpc = Box::pin(inner.rpc_on(&transport, ping));
    tokio::select! {
        biased;
        _ = &mut rpc => panic!("RPC completed without a writer"),
        _ = std::future::ready(()) => {}
    }
    assert_eq!(inner.pending.lock().unwrap().len(), 1);
    drop(rpc);
    assert!(inner.pending.lock().unwrap().is_empty());
    drop(transport);
    let sink = Box::pin(futures_util::sink::unfold((), |(), _: WsMessage| async {
        Err::<(), _>("cancelled frame reached the socket")
    }));
    assert!(matches!(
        inner.write_loop(sink, queue).await,
        Err(Error::Disconnected(_))
    ));
}
