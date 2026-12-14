use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    time::timeout,
};
use turntf_p2p::{Config, Error, Offer, MAX_DATAGRAM};

const PHONE: (i64, i64) = (1, 2);

fn only_reflexive(body: &[u8]) -> String {
    let mut s: serde_json::Value = serde_json::from_slice(body).unwrap();
    let candidates = s["candidates"].as_array_mut().unwrap();
    candidates.retain(|c| c.as_str().unwrap().contains(" typ srflx"));
    assert!(
        !candidates.is_empty(),
        "STUN returned no reflexive candidates"
    );
    s.to_string()
}

async fn exchange(stun: Option<String>) -> (Offer, Child, String) {
    let config = Config {
        stun: stun.clone().into_iter().collect(),
        allow_loopback: true,
    };
    let offer = Offer::gather(config, PHONE).await.unwrap();
    let mut go = Command::new(
        std::env::var_os("TURNTF_P2P_GO").expect("set TURNTF_P2P_GO to the Go interop binary"),
    )
    .env("TURNTF_P2P_STUN", stun.as_deref().unwrap_or_default())
    .kill_on_drop(true)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .spawn()
    .unwrap();
    let mut stdin = go.stdin.take().unwrap();
    if stun.is_some() {
        stdin
            .write_all(only_reflexive(offer.body()).as_bytes())
            .await
            .unwrap();
    } else {
        stdin.write_all(offer.body()).await.unwrap();
    }
    stdin.write_all(b"\n").await.unwrap();
    drop(stdin);
    let mut answer = String::new();
    let mut reader = BufReader::new(go.stdout.take().unwrap());
    timeout(Duration::from_secs(10), reader.read_line(&mut answer))
        .await
        .unwrap()
        .unwrap();
    if stun.is_some() {
        answer = only_reflexive(answer.as_bytes());
    }
    assert!(offer.matches(PHONE, answer.as_bytes()));
    (offer, go, answer)
}

#[tokio::test]
#[ignore = "requires TURNTF_P2P_GO"]
async fn rust_to_go_datagrams() {
    let (offer, mut go, answer) = exchange(None).await;
    assert!(!offer.matches((1, 3), answer.as_bytes()));
    let mut stale: serde_json::Value = serde_json::from_str(&answer).unwrap();
    stale["id"] = "00000000000000000000000000000000".into();
    assert!(!offer.matches(PHONE, stale.to_string().as_bytes()));
    let session = offer.connect(PHONE, answer.as_bytes()).await.unwrap();
    assert!(matches!(session.send(&[]), Err(Error::Size)));
    assert!(matches!(
        session.send(&[0; MAX_DATAGRAM + 1]),
        Err(Error::Size)
    ));
    for size in [1, 252, MAX_DATAGRAM] {
        let data: Vec<u8> = (0..size).map(|i| i as u8).collect();
        session.send(&data).unwrap();
        let echo = timeout(Duration::from_secs(3), session.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(echo, data);
    }
    session.send(b"done").unwrap();
    assert!(timeout(Duration::from_secs(3), go.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    timeout(Duration::from_secs(7), session.closed())
        .await
        .unwrap();
    assert!(session.send(b"closed").is_err());
}

#[tokio::test]
#[ignore = "requires TURNTF_P2P_GO"]
async fn substituted_certificate_fails_handshake() {
    let (offer, _go, answer) = exchange(None).await;
    let mut answer: serde_json::Value = serde_json::from_str(&answer).unwrap();
    let ours: serde_json::Value = serde_json::from_slice(offer.body()).unwrap();
    answer["cert"] = ours["cert"].clone();
    assert!(matches!(
        offer.connect(PHONE, answer.to_string().as_bytes()).await,
        Err(Error::Connection(_)) | Err(Error::Identity)
    ));
}

#[tokio::test]
#[ignore = "requires TURNTF_P2P_GO"]
async fn reflexive_candidates_only() {
    use stun::{
        message::{Message, BINDING_SUCCESS},
        xoraddr::XorMappedAddress,
    };
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let url = format!("stun:{}", socket.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut buf = [0; 2048];
        loop {
            let (n, addr) = socket.recv_from(&mut buf).await.unwrap();
            let mut request = Message::new();
            request.write(&buf[..n]).unwrap();
            let mut response = Message::new();
            response
                .build(&[
                    Box::new(request.transaction_id),
                    Box::new(BINDING_SUCCESS),
                    Box::new(XorMappedAddress {
                        ip: addr.ip(),
                        port: addr.port(),
                    }),
                ])
                .unwrap();
            socket.send_to(&response.raw, addr).await.unwrap();
        }
    });
    let (offer, mut go, answer) = exchange(Some(url)).await;
    server.abort();
    let session = offer.connect(PHONE, answer.as_bytes()).await.unwrap();
    session.send(b"srflx").unwrap();
    assert_eq!(
        timeout(Duration::from_secs(3), session.recv())
            .await
            .unwrap()
            .unwrap(),
        b"srflx"
    );
    session.send(b"done").unwrap();
    assert!(timeout(Duration::from_secs(3), go.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
}
