use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use prost::Message;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_tungstenite::{accept_async, tungstenite::Message as WsMessage, WebSocketStream};
use turntf::{
    hashed_password, Client, ClientEvent, ClientSubscription, Config, Error, SessionRef,
    StreamFrame, StreamFrameKind, UserRef, DEFAULT_STREAM_MAX_FRAME,
};

mod pb {
    include!(concat!(env!("OUT_DIR"), "/notifier.client.v1.rs"));
}

use pb::{client_envelope::Body as Request, server_envelope::Body as Response};
type Socket = WebSocketStream<TcpStream>;
const WAIT: Duration = Duration::from_secs(3);

async fn request(ws: &mut Socket) -> Request {
    let frame = timeout(WAIT, ws.next()).await.unwrap().unwrap().unwrap();
    pb::ClientEnvelope::decode(frame.into_data())
        .unwrap()
        .body
        .unwrap()
}

async fn respond(ws: &mut Socket, body: Response) {
    let data = pb::ServerEnvelope { body: Some(body) }.encode_to_vec();
    ws.send(WsMessage::Binary(data.into())).await.unwrap();
}

async fn event(events: &mut ClientSubscription) -> ClientEvent {
    timeout(WAIT, events.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

async fn login(listener: &TcpListener, name: &str) -> Socket {
    let (stream, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    let mut ws = accept_async(stream).await.unwrap();
    assert!(matches!(request(&mut ws).await, Request::Login(_)));
    respond(
        &mut ws,
        Response::LoginResponse(pb::LoginResponse {
            user: Some(pb::User {
                node_id: 1,
                user_id: 2,
                ..Default::default()
            }),
            protocol_version: "client-v1alpha5".into(),
            session_ref: Some(pb::SessionRef {
                serving_node_id: 1,
                session_id: name.into(),
            }),
        }),
    )
    .await;
    ws
}

async fn connected() -> (Client, ClientSubscription, TcpListener, Socket) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = Config::new_with_login_name(
        format!("http://{}", listener.local_addr().unwrap()),
        "test",
        hashed_password("test"),
    );
    config.stream_send_pending_limit = 2;
    config.request_timeout = Duration::from_millis(300);
    config.initial_reconnect_delay = Duration::from_millis(5);
    config.realtime_stream = true;
    let client = Client::new(config).unwrap();
    let mut events = client.subscribe().await;
    let (result, ws) = tokio::join!(timeout(WAIT, client.connect()), login(&listener, "first"));
    result.unwrap().unwrap();
    let info = client.current_login().await.unwrap();
    assert_eq!(event(&mut events).await, ClientEvent::Login(info));
    (client, events, listener, ws)
}

fn target() -> UserRef {
    UserRef {
        node_id: 3,
        user_id: 4,
    }
}
fn frame(epoch: u64) -> StreamFrame {
    StreamFrame {
        offset: 123,
        window: 456,
        payload: vec![7, 8],
        ..StreamFrame::new([5; 16], StreamFrameKind::Data, epoch)
    }
}

#[tokio::test]
async fn tracked_sends_are_bounded_and_correlated_by_request_and_epoch() {
    let (client, mut events, _listener, mut ws) = connected().await;
    let session = SessionRef {
        serving_node_id: 9,
        session_id: "peer".into(),
    };
    let first = client
        .send_stream_frame_tracked(target(), session.clone(), frame(11))
        .await
        .unwrap();
    let second = client
        .send_stream_frame_tracked(target(), None, frame(12))
        .await
        .unwrap();
    assert_ne!(first, second);
    assert_ne!(first, 0);
    assert_eq!(
        client
            .send_stream_frame_tracked(target(), None, frame(13))
            .await,
        Err(Error::StreamSendPendingFull)
    );
    client
        .send_stream_frame(target(), None, frame(14))
        .await
        .unwrap();
    for (id, epoch) in [(first, 11), (second, 12), (0, 14)] {
        let Request::StreamFrame(req) = request(&mut ws).await else {
            panic!()
        };
        assert_eq!(
            (req.request_id, req.epoch, req.offset, req.window),
            (id, epoch, 123, 456)
        );
        assert_eq!(req.target.unwrap().user_id, 4);
        assert_eq!(
            req.target_session.map(|s| s.session_id),
            (id == first).then(|| "peer".to_owned())
        );
        assert_eq!(req.stream_id.as_ref(), &[5; 16]);
        assert_eq!(req.kind, 4);
        assert_eq!(req.payload.as_ref(), &[7, 8]);
    }
    for _ in 0..2 {
        respond(
            &mut ws,
            Response::StreamFrameResult(pb::StreamFrameResult { request_id: second }),
        )
        .await;
    }
    respond(
        &mut ws,
        Response::Error(pb::Error {
            request_id: first,
            code: "stream_rejected".into(),
            ..Default::default()
        }),
    )
    .await;
    let ClientEvent::StreamSendResult(ok) = event(&mut events).await else {
        panic!()
    };
    assert_eq!(
        (ok.request_id, ok.metadata.epoch, ok.result),
        (second, 12, Ok(()))
    );
    let ClientEvent::StreamSendResult(err) = event(&mut events).await else {
        panic!()
    };
    assert_eq!((err.request_id, err.metadata.epoch), (first, 11));
    assert_eq!(err.metadata.target_session, Some(session));
    assert!(
        matches!(err.result, Err(Error::Server(e)) if e.code == "stream_rejected" && e.request_id == first)
    );
    let id = client
        .send_stream_frame_tracked(target(), None, frame(15))
        .await
        .unwrap();
    client.close().await.unwrap();
    assert!(client.current_login().await.is_none());
    assert!(matches!(
        event(&mut events).await,
        ClientEvent::Disconnect(Error::Closed(_))
    ));
    assert!(
        matches!(event(&mut events).await, ClientEvent::StreamSendResult(r) if r.request_id == id && matches!(r.result, Err(Error::Closed(_))))
    );
    assert!(events.next().await.is_none());
}

#[tokio::test]
async fn dedicated_legacy_and_plain_packets_are_dispatched_separately() {
    let (client, mut events, _listener, mut ws) = connected().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    client.set_relay_packet_tx(Some(tx)).await;
    let mut push = pb::StreamFramePushed {
        sender: Some(pb::UserRef {
            node_id: 3,
            user_id: 4,
        }),
        recipient: Some(pb::UserRef {
            node_id: 1,
            user_id: 2,
        }),
        source_session: Some(pb::SessionRef {
            serving_node_id: 9,
            session_id: "origin".into(),
        }),
        kind: 4,
        epoch: 11,
        offset: 123,
        window: 456,
        payload: vec![7, 8].into(),
        stream_id: vec![5; 15].into(),
    };
    respond(&mut ws, Response::StreamFrame(push.clone())).await;
    assert!(matches!(
        event(&mut events).await,
        ClientEvent::Error(Error::Protocol(_))
    ));
    push.stream_id = vec![5; 16].into();
    respond(&mut ws, Response::StreamFrame(push)).await;
    let ClientEvent::Stream {
        packet,
        frame: data,
    } = event(&mut events).await
    else {
        panic!()
    };
    assert_eq!(data, frame(11));
    assert_eq!(packet.sender, target());
    assert_eq!(packet.target_session.unwrap().session_id, "origin");
    for body in [frame(10).marshal_binary().unwrap(), b"normal".to_vec()] {
        respond(
            &mut ws,
            Response::PacketPushed(pb::PacketPushed {
                packet: Some(pb::Packet {
                    body: body.into(),
                    ..Default::default()
                }),
            }),
        )
        .await;
    }
    assert!(
        matches!(event(&mut events).await, ClientEvent::Stream {frame: f, ..} if f == frame(10))
    );
    assert!(matches!(event(&mut events).await, ClientEvent::Packet(pkt) if pkt.body == b"normal"));
    assert!(rx.try_recv().is_err());
    let mut too_large = frame(11);
    too_large.payload.resize(DEFAULT_STREAM_MAX_FRAME + 1, 0);
    assert!(matches!(
        client.send_stream_frame(target(), None, too_large).await,
        Err(Error::Validation(_))
    ));
    client.close().await.unwrap();
}

#[tokio::test]
async fn oversized_incoming_message_disconnects_without_dispatch() {
    let (client, mut events, _listener, mut ws) = connected().await;
    // 服务端可能在读完头部后就关闭连接，发送方无需等到完整消息写入。
    let _ = ws
        .send(WsMessage::Binary(vec![0; (1 << 20) + 1].into()))
        .await;
    assert!(matches!(
        event(&mut events).await,
        ClientEvent::Disconnect(Error::Connection(_))
    ));
    client.close().await.unwrap();
}

#[tokio::test]
async fn ping_server_error_preserves_session_but_timeout_fails_pending_and_reconnects() {
    let (client, mut events, listener, mut ws) = connected().await;
    let id = client
        .send_stream_frame_tracked(target(), None, frame(1))
        .await
        .unwrap();
    assert!(matches!(request(&mut ws).await, Request::StreamFrame(_)));
    let (ping, ()) = tokio::join!(client.ping(), async {
        let Request::Ping(ping) = request(&mut ws).await else {
            panic!()
        };
        respond(
            &mut ws,
            Response::Error(pb::Error {
                request_id: ping.request_id,
                code: "busy".into(),
                ..Default::default()
            }),
        )
        .await;
    });
    assert!(matches!(ping, Err(Error::Server(e)) if e.code == "busy"));
    assert_eq!(client.session_ref().await.unwrap().session_id, "first");
    assert!(matches!(client.ping().await, Err(Error::Connection(_))));
    assert!(matches!(request(&mut ws).await, Request::Ping(_)));
    assert!(
        matches!(event(&mut events).await, ClientEvent::StreamSendResult(r) if r.request_id == id && matches!(r.result, Err(Error::Disconnected(_))))
    );
    assert!(matches!(
        event(&mut events).await,
        ClientEvent::Disconnect(_)
    ));
    assert!(client.current_login().await.is_none());
    let _new = login(&listener, "second").await;
    assert!(matches!(event(&mut events).await, ClientEvent::Error(_)));
    assert!(
        matches!(event(&mut events).await, ClientEvent::Login(info) if info.session_ref.session_id == "second")
    );
    client.close().await.unwrap();
}
