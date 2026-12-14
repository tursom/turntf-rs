use base64::{engine::general_purpose::STANDARD, Engine};
use std::{net::UdpSocket, time::Duration};
use tokio::{sync::oneshot, time::timeout};
use turntf_p2p::{Config, Error, Offer, Peer, Session, MAX_DATAGRAM};

const CLIENT: Peer = (1, 1);
const SERVER: Peer = (1, 2);

fn local() -> Config {
    Config {
        allow_loopback: true,
        ..Default::default()
    }
}

#[tokio::test]
async fn reject_untrusted_stun_and_invalid_peer() {
    for url in ["turn:127.0.0.1:3478", "stuns:127.0.0.1:5349", "bad"] {
        let cfg = Config {
            stun: vec![url.into()],
            ..Default::default()
        };
        assert!(matches!(
            Offer::gather(cfg, (1, 2)).await,
            Err(Error::Config)
        ));
    }
    assert!(matches!(
        Offer::gather(Config::default(), (1, 0)).await,
        Err(Error::Config)
    ));
}

fn loopback_port(body: &[u8]) -> u16 {
    let body: serde_json::Value = serde_json::from_slice(body).unwrap();
    let port = body["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c.as_str())
        .find(|c| c.contains(" 127.0.0.1 "))
        .unwrap()
        .split_ascii_whitespace()
        .nth(5)
        .unwrap()
        .parse::<u16>()
        .unwrap();
    assert!(UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, port)).is_err());
    port
}

async fn assert_released(port: u16) {
    let addr = (std::net::Ipv4Addr::LOCALHOST, port);
    timeout(Duration::from_secs(2), async {
        while UdpSocket::bind(addr).is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn discarded_offer_releases_udp_port() {
    let offer = Offer::gather(local(), SERVER).await.unwrap();
    let port = loopback_port(offer.body());
    drop(offer);
    assert_released(port).await;
}

#[tokio::test]
async fn answer_callback_timeout_releases_udp_port() {
    let offer = Offer::gather(local(), SERVER).await.unwrap();
    let mut port = None;
    let result = local()
        .accept_with_timeout(CLIENT, CLIENT, offer.body(), Duration::from_secs(1), |b| {
            port = Some(loopback_port(&b));
            std::future::pending()
        })
        .await;
    assert!(matches!(result, Err(Error::Timeout("accept"))));
    assert_released(port.unwrap()).await;
}

#[tokio::test]
async fn rejects_untrusted_sender_wrong_role_and_invalid_leaf_before_answer() {
    let offer = Offer::gather(local(), SERVER).await.unwrap();
    let reject = |_: Vec<u8>| async { panic!("unexpected answer") };
    for (allowed, sender) in [(CLIENT, (2, 1)), (CLIENT, SERVER), ((0, 1), (0, 1))] {
        assert!(matches!(
            local().accept(allowed, sender, offer.body(), reject).await,
            Err(Error::Signal)
        ));
    }
    let body: serde_json::Value = serde_json::from_slice(offer.body()).unwrap();
    assert!(!offer.matches(SERVER, offer.body()));
    let mut der = STANDARD.decode(body["cert"].as_str().unwrap()).unwrap();
    *der.last_mut().unwrap() ^= 1;
    let bad_signature = STANDARD.encode(der);
    for (key, value) in [
        ("type", "turntf_p2p_answer"),
        ("id", "ABCDEF0123456789ABCDEF0123456789"),
        ("cert", "YWJj"),
        ("cert", bad_signature.as_str()),
        ("sender", "1:1"),
    ] {
        let mut invalid = body.clone();
        invalid[key] = value.into();
        assert!(matches!(
            local()
                .accept(CLIENT, CLIENT, invalid.to_string().as_bytes(), reject)
                .await,
            Err(Error::Signal | Error::Identity)
        ));
    }
}

async fn exchange(offer: Offer, body: &[u8]) -> (Result<Session, Error>, Result<Session, Error>) {
    let (tx, rx) = oneshot::channel();
    let cfg = local();
    let server = cfg.accept(CLIENT, CLIENT, body, |answer| async move {
        tx.send(answer).map_err(|_| Error::Signal)
    });
    let client = async {
        let answer = rx.await.unwrap();
        assert!(offer.matches(SERVER, &answer));
        offer.connect(SERVER, &answer).await
    };
    tokio::join!(server, client)
}

#[tokio::test]
async fn rust_peers_exchange_datagrams() {
    let offer = Offer::gather(local(), SERVER).await.unwrap();
    let body = offer.body().to_vec();
    let (server, client) = exchange(offer, &body).await;
    let (server, client) = (server.unwrap(), client.unwrap());
    for size in [1, MAX_DATAGRAM] {
        let data = vec![0xab; size];
        for (tx, rx) in [(&client, &server), (&server, &client)] {
            tx.send(&data).unwrap();
            let recv = timeout(Duration::from_secs(2), rx.recv()).await.unwrap();
            assert_eq!(recv.unwrap(), data);
        }
    }
}

#[tokio::test]
async fn server_rejects_substituted_client_certificate() {
    let offer = Offer::gather(local(), SERVER).await.unwrap();
    let other = Offer::gather(local(), SERVER).await.unwrap();
    let mut body: serde_json::Value = serde_json::from_slice(offer.body()).unwrap();
    body["cert"] =
        serde_json::from_slice::<serde_json::Value>(other.body()).unwrap()["cert"].clone();
    let (server, _) = exchange(offer, body.to_string().as_bytes()).await;
    assert!(matches!(
        server,
        Err(Error::Connection(_) | Error::Identity)
    ));
}

#[tokio::test]
async fn rejects_wrong_session_sender_and_invalid_payload() {
    let offer = Offer::gather(local(), SERVER).await.unwrap();
    let mut body: serde_json::Value = serde_json::from_slice(offer.body()).unwrap();
    body["type"] = "turntf_p2p_answer".into();
    let answer = body.to_string();
    assert!(offer.matches((1, 2), answer.as_bytes()));
    assert!(!offer.matches((2, 2), answer.as_bytes()));
    assert!(!offer.matches((1, 2), &[0; 16385]));
    for (field, value) in [
        ("version", 2.into()),
        ("id", "stale".into()),
        ("candidates", serde_json::json!([])),
        ("pwd", "".into()),
        ("cert", "!".into()),
    ] {
        let mut invalid = body.clone();
        invalid[field] = value;
        assert!(!offer.matches((1, 2), invalid.to_string().as_bytes()));
    }
    assert!(matches!(
        offer.connect((1, 3), answer.as_bytes()).await,
        Err(Error::Signal)
    ));
}
