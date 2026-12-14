use std::{net::UdpSocket, time::Duration};
use tokio::time::timeout;
use turntf_p2p::{Config, Error, Offer};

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

#[tokio::test]
async fn discarded_offer_releases_udp_port() {
    let offer = Offer::gather(
        Config {
            allow_loopback: true,
            ..Default::default()
        },
        (1, 2),
    )
    .await
    .unwrap();
    let body: serde_json::Value = serde_json::from_slice(offer.body()).unwrap();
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
    let addr = (std::net::Ipv4Addr::LOCALHOST, port);
    assert!(UdpSocket::bind(addr).is_err());
    drop(offer);
    timeout(Duration::from_secs(2), async {
        while UdpSocket::bind(addr).is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn rejects_wrong_session_sender_and_invalid_payload() {
    let offer = Offer::gather(
        Config {
            allow_loopback: true,
            ..Default::default()
        },
        (1, 2),
    )
    .await
    .unwrap();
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
